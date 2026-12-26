//! Retention: keeps the data folder from growing without bound.
//!
//! Each limit is off unless set (nothing is ever trimmed by default). One is a
//! server setting changed while running: how long the threads of closed cards
//! are kept (`aurora_store::thread_retention`). A thread's folder
//! `contexts/<id>` is renamed aside before its removal commits and deleted
//! after, so a crash leaves either the thread or a folder the next pass deletes.
//! The other four are start flags:
//! the age of operational events, the age of finished runs' transcripts, the
//! total size of finished runs' transcripts and the age of the webhook delivery
//! log (settled deliveries and their tries; never one still waiting). What may go is decided in
//! `aurora_store::retention`: the audit trail (issue, comment, document, link,
//! user, key and run creation/finish events) is never removed, an active run
//! keeps its transcript, and an event a consumer has not acknowledged stays.
//! The run row, its output tail and its recorded transcript size stay when the
//! file goes. Request ids have their own retention (`AURORA_REQUEST_RETENTION_DAYS`).
//!
//! A transcript is first marked removed in the database, then the file is
//! deleted. A crash in between leaves a file that the start-up pass deletes.

use std::path::Path;
use std::time::Duration;

use aurora_store::auth::Principal;
use aurora_store::failpoints::{self, Point};
use aurora_store::retention::{self, PRUNE_BATCH, TranscriptEntry};
use aurora_store::runs::transcript_path;
use aurora_store::{Rejection, Store, StoreError, now_millis, thread_retention, webhooks};
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::Deserialize;
use serde_json::json;
use tokio::task::JoinHandle;

use crate::routes::{ApiJson, ApiResult};
use crate::{idem, transcript};

/// Ends the name of a thread's folder that is being removed.
const SET_ASIDE: &str = ".removing";

/// How often a pass runs unless `--retention-every-secs` says otherwise.
pub const DEFAULT_EVERY: Duration = Duration::from_secs(3600);
/// The first pass after start-up waits this long so start-up stays quick.
const FIRST_PASS_AFTER: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Policy {
    /// Operational events older than this are removed.
    pub events_max_age: Option<Duration>,
    /// Transcripts of runs that ended longer ago than this are removed.
    pub transcripts_max_age: Option<Duration>,
    /// Oldest finished transcripts are removed until the rest fit in this.
    pub transcripts_max_bytes: Option<u64>,
    /// Webhook deliveries (and their tries) that settled longer ago than this
    /// are removed; a delivery still waiting to be sent never is.
    pub webhook_log_max_age: Option<Duration>,
    /// Time between passes; `None` means [`DEFAULT_EVERY`].
    pub every: Option<Duration>,
}

impl Policy {
    pub fn is_off(&self) -> bool {
        self.events_max_age.is_none()
            && self.transcripts_max_age.is_none()
            && self.transcripts_max_bytes.is_none()
            && self.webhook_log_max_age.is_none()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Outcome {
    pub events_pruned: usize,
    pub webhook_deliveries_removed: usize,
    pub transcripts_removed: usize,
    pub transcript_bytes_freed: u64,
    pub threads_removed: usize,
}

/// Which transcripts to remove: the old ones, then the oldest until the rest
/// fit the size limit. `sizes` holds the size of each entry's file on disk (0
/// when there is none); `entries` is oldest first.
pub fn choose_transcripts(
    entries: &[TranscriptEntry],
    sizes: &[u64],
    now: i64,
    policy: &Policy,
) -> Vec<usize> {
    let mut chosen = vec![false; entries.len()];
    if let Some(age) = policy.transcripts_max_age {
        let cutoff = now.saturating_sub(i64::try_from(age.as_millis()).unwrap_or(i64::MAX));
        for (i, entry) in entries.iter().enumerate() {
            chosen[i] = entry.finished < cutoff;
        }
    }
    if let Some(limit) = policy.transcripts_max_bytes {
        let mut total: u64 = sizes
            .iter()
            .zip(&chosen)
            .filter(|(_, gone)| !**gone)
            .map(|(size, _)| *size)
            .sum();
        for (i, size) in sizes.iter().enumerate() {
            if total <= limit {
                break;
            }
            if !chosen[i] && *size > 0 {
                chosen[i] = true;
                total -= size;
            }
        }
    }
    chosen
        .iter()
        .enumerate()
        .filter_map(|(i, gone)| gone.then_some(i))
        .collect()
}

fn remove_file(path: &Path) -> std::io::Result<u64> {
    let size = std::fs::metadata(path).map_or(0, |m| m.len());
    match std::fs::remove_file(path) {
        Ok(()) => Ok(size),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(err) => Err(err),
    }
}

fn set_aside(data_dir: &Path, context_id: i64) -> std::io::Result<()> {
    let folders = data_dir.join("contexts");
    let aside = folders.join(format!("{context_id}-{}{SET_ASIDE}", now_millis()));
    match std::fs::rename(folders.join(context_id.to_string()), aside) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    }
}

fn delete_set_aside(data_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(data_dir.join("contexts")) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry.file_name().to_string_lossy().ends_with(SET_ASIDE) {
            continue;
        }
        if let Err(err) = std::fs::remove_dir_all(entry.path()) {
            tracing::warn!(error = %err, "could not delete the folder of a removed thread; the next pass tries again");
        }
    }
}

/// Removes the threads of long closed cards, one short write each. Returns how
/// many went.
async fn remove_threads(store: &Store, data_dir: &Path) -> Result<usize, StoreError> {
    let mut removed = 0;
    let found = store
        .read(|c| thread_retention::expired(c, now_millis()))
        .await?;
    for id in found {
        let dir = data_dir.to_path_buf();
        let gone = store
            .write_background(move |tx| {
                if !thread_retention::remove(tx, now_millis(), id)? {
                    return Ok(false);
                }
                set_aside(&dir, id).map_err(|err| {
                    Rejection::Conflict(format!("could not set the thread's folder aside: {err}"))
                })?;
                failpoints::hit(Point::ThreadMidRemove);
                Ok(true)
            })
            .await;
        match gone {
            Ok(true) => removed += 1,
            Ok(false) => {}
            // A folder in use stays with its thread until a later pass.
            Err(StoreError::Rejected(why)) => {
                tracing::warn!(context = id, %why, "an old thread was not removed");
            }
            Err(err) => return Err(err),
        }
    }
    if removed > 0 {
        failpoints::hit(Point::ThreadBeforeDelete);
    }
    let dir = data_dir.to_path_buf();
    if let Err(err) = tokio::task::spawn_blocking(move || delete_set_aside(&dir)).await {
        tracing::warn!(error = %err, "deleting removed threads' folders failed unexpectedly");
    }
    Ok(removed)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ThreadSettings {
    /// `null` keeps threads for ever.
    keep_days: Option<u32>,
}

/// `GET /api/v1/settings/threads`.
pub(crate) async fn get_thread_settings(State(store): State<Store>) -> ApiResult<Response> {
    let keep_days = store.read(thread_retention::keep_days).await?;
    Ok(Json(json!({ "keep_days": keep_days })).into_response())
}

/// `PUT /api/v1/settings/threads`. Owner only.
pub(crate) async fn put_thread_settings(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    ApiJson(change): ApiJson<ThreadSettings>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        let days = change.keep_days.map(|n| n.to_string());
        thread_retention::set_keep_days(tx, now_millis(), &actor, days.as_deref())?;
        Ok(json!({ "keep_days": thread_retention::keep_days(tx)? }))
    })
    .await
}

/// One pass. `sweep` also deletes the files of transcripts already marked
/// removed (what a crash between the mark and the delete leaves).
pub async fn run_pass(store: &Store, policy: &Policy, sweep: bool) -> Result<Outcome, StoreError> {
    let mut outcome = Outcome::default();
    if let Some(age) = policy.events_max_age {
        let age = i64::try_from(age.as_millis()).unwrap_or(i64::MAX);
        loop {
            let now = now_millis();
            let removed = store
                .write_background(move |tx| retention::prune_events(tx, now, age, PRUNE_BATCH))
                .await?;
            outcome.events_pruned += removed;
            if removed < PRUNE_BATCH {
                break;
            }
            tokio::task::yield_now().await;
        }
    }
    if let Some(age) = policy.webhook_log_max_age {
        let age = i64::try_from(age.as_millis()).unwrap_or(i64::MAX);
        loop {
            let cutoff = now_millis().saturating_sub(age);
            let removed = store
                .write_background(move |tx| webhooks::prune_log(tx, cutoff, PRUNE_BATCH))
                .await?;
            outcome.webhook_deliveries_removed += removed;
            if removed < PRUNE_BATCH {
                break;
            }
            tokio::task::yield_now().await;
        }
    }
    let dir = transcript::data_dir(store);
    outcome.threads_removed = remove_threads(store, &dir).await?;
    if sweep {
        let ids = store.read(retention::removed_transcripts).await?;
        let dir = dir.clone();
        let freed = tokio::task::spawn_blocking(move || {
            ids.iter()
                .map(|id| match remove_file(&transcript_path(&dir, *id)) {
                    Ok(size) => size,
                    Err(err) => {
                        tracing::warn!(run = id, error = %err, "could not delete a removed transcript");
                        0
                    }
                })
                .sum::<u64>()
        })
        .await
        .unwrap_or(0);
        outcome.transcript_bytes_freed += freed;
    }
    if policy.transcripts_max_age.is_some() || policy.transcripts_max_bytes.is_some() {
        let entries = store.read(retention::transcript_candidates).await?;
        let sizes = {
            let dir = dir.clone();
            let ids: Vec<i64> = entries.iter().map(|e| e.run_id).collect();
            tokio::task::spawn_blocking(move || {
                ids.iter()
                    .map(|id| std::fs::metadata(transcript_path(&dir, *id)).map_or(0, |m| m.len()))
                    .collect::<Vec<u64>>()
            })
            .await
            .unwrap_or_default()
        };
        if sizes.len() == entries.len() {
            for i in choose_transcripts(&entries, &sizes, now_millis(), policy) {
                let id = entries[i].run_id;
                let now = now_millis();
                let marked = store
                    .write_background(move |tx| retention::mark_transcript_removed(tx, id, now))
                    .await?;
                if !marked {
                    continue;
                }
                let path = transcript_path(&dir, id);
                let freed = tokio::task::spawn_blocking(move || remove_file(&path))
                    .await
                    .unwrap_or(Ok(0));
                match freed {
                    Ok(size) => outcome.transcript_bytes_freed += size,
                    Err(err) => {
                        tracing::warn!(run = id, error = %err, "could not delete a transcript; the next start-up deletes it");
                    }
                }
                outcome.transcripts_removed += 1;
            }
        }
    }
    Ok(outcome)
}

/// Runs a pass shortly after start-up and then every `policy.every` until
/// aborted. It runs with every start limit off too: the threads' setting can be
/// made while the server runs.
pub fn spawn(store: Store, policy: Policy) -> JoinHandle<()> {
    let every = policy.every.unwrap_or(DEFAULT_EVERY);
    crate::supervise::spawn_supervised("retention", async move {
        tokio::time::sleep(FIRST_PASS_AFTER.min(every)).await;
        let mut sweep = true;
        loop {
            match run_pass(&store, &policy, sweep).await {
                Ok(done) => {
                    sweep = false;
                    if done != Outcome::default() {
                        tracing::info!(
                            events_pruned = done.events_pruned,
                            webhook_deliveries_removed = done.webhook_deliveries_removed,
                            transcripts_removed = done.transcripts_removed,
                            bytes_freed = done.transcript_bytes_freed,
                            threads_removed = done.threads_removed,
                            "retention pass"
                        );
                    }
                }
                Err(StoreError::Closed) => return Ok(()),
                Err(err) => tracing::warn!(error = %err, "retention pass failed"),
            }
            tokio::time::sleep(every).await;
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(run_id: i64, finished: i64) -> TranscriptEntry {
        TranscriptEntry {
            run_id,
            finished,
            recorded_bytes: 0,
        }
    }

    #[test]
    fn age_removes_the_old_and_size_removes_the_oldest_until_it_fits() {
        let entries = [entry(1, 100), entry(2, 200), entry(3, 300), entry(4, 400)];
        let sizes = [10, 10, 10, 10];
        let day = Duration::from_millis(250);
        let by_age = Policy {
            transcripts_max_age: Some(day),
            ..Policy::default()
        };
        assert_eq!(choose_transcripts(&entries, &sizes, 500, &by_age), [0, 1]);
        let by_size = Policy {
            transcripts_max_bytes: Some(25),
            ..Policy::default()
        };
        assert_eq!(choose_transcripts(&entries, &sizes, 500, &by_size), [0, 1]);
        let both = Policy {
            transcripts_max_age: Some(day),
            transcripts_max_bytes: Some(10),
            ..Policy::default()
        };
        assert_eq!(choose_transcripts(&entries, &sizes, 500, &both), [0, 1, 2]);
        assert!(choose_transcripts(&entries, &sizes, 500, &Policy::default()).is_empty());
    }

    #[test]
    fn size_never_picks_an_entry_without_a_file() {
        let entries = [entry(1, 100), entry(2, 200)];
        let by_size = Policy {
            transcripts_max_bytes: Some(5),
            ..Policy::default()
        };
        assert_eq!(choose_transcripts(&entries, &[0, 10], 500, &by_size), [1]);
    }
}
