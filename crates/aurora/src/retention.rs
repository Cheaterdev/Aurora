//! Retention: keeps the data folder from growing without bound.
//!
//! Four limits, each off unless set (nothing is ever trimmed by default):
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

use aurora_store::retention::{self, PRUNE_BATCH, TranscriptEntry};
use aurora_store::runs::transcript_path;
use aurora_store::webhooks;
use aurora_store::{Store, StoreError, now_millis};
use tokio::task::JoinHandle;

use crate::transcript;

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
/// aborted. Does nothing (no task) when every limit is off.
pub fn spawn(store: Store, policy: Policy) -> Option<JoinHandle<()>> {
    if policy.is_off() {
        return None;
    }
    let every = policy.every.unwrap_or(DEFAULT_EVERY);
    Some(crate::supervise::spawn_supervised(
        "retention",
        async move {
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
                                "retention pass"
                            );
                        }
                    }
                    Err(StoreError::Closed) => return Ok(()),
                    Err(err) => tracing::warn!(error = %err, "retention pass failed"),
                }
                tokio::time::sleep(every).await;
            }
        },
    ))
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
