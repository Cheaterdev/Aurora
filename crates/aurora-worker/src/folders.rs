//! The folders `contexts/<id>` of threads the server removed. Each poll's
//! answer may name some; the next poll says which are gone. The server names a
//! folder until it hears that, and never gives an id twice, so a lost answer or
//! a crash here only repeats the removal.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::log::Log;

/// Ends the name of a folder that is being removed.
const SET_ASIDE: &str = ".removing";

#[derive(Default)]
pub(crate) struct Removals {
    /// Gone, and the server has not answered a poll that says so.
    pub(crate) removed: BTreeSet<i64>,
    /// Could not be moved aside (in use): tried again before each poll.
    pub(crate) kept: BTreeSet<i64>,
}

impl Removals {
    pub(crate) fn remove(&mut self, work_dir: &Path, ids: &[i64], log: &Log) {
        let folders = work_dir.join("contexts");
        for &id in ids {
            let from = folders.join(id.to_string());
            match std::fs::rename(&from, folders.join(format!("{id}{SET_ASIDE}"))) {
                Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
                    if self.kept.insert(id) {
                        log.line(&format!(
                            "could not remove the folder of thread {id}: {err}; trying again"
                        ));
                    }
                }
                _ => {
                    self.kept.remove(&id);
                    self.removed.insert(id);
                }
            }
        }
    }

    pub(crate) fn retry(&mut self, work_dir: &Path, log: &Log) {
        if self.kept.is_empty() {
            return;
        }
        let ids: Vec<i64> = self.kept.iter().copied().collect();
        self.remove(work_dir, &ids, log);
        sweep(work_dir.to_path_buf(), log.clone());
    }
}

/// Deletes what was set aside, a crash's leftovers included, off the loop.
pub(crate) fn sweep(work_dir: PathBuf, log: Log) {
    tokio::task::spawn_blocking(move || {
        let Ok(entries) = std::fs::read_dir(work_dir.join("contexts")) else {
            return;
        };
        for entry in entries.flatten() {
            if !entry.file_name().to_string_lossy().ends_with(SET_ASIDE) {
                continue;
            }
            // Another sweep may have been first.
            if let Err(err) = std::fs::remove_dir_all(entry.path())
                && err.kind() != std::io::ErrorKind::NotFound
            {
                log.line(&format!(
                    "could not delete a removed thread's folder: {err}"
                ));
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_folder_that_cannot_be_moved_is_tried_again() {
        let dir = tempfile::tempdir().unwrap();
        let log = Log::to_file(&dir.path().join("worker.log"), 1024, false).unwrap();
        let folders = dir.path().join("contexts");
        // A full folder in the way of the name it is set aside under.
        let in_the_way = folders.join(format!("7{SET_ASIDE}"));
        std::fs::create_dir_all(in_the_way.join("x")).unwrap();
        std::fs::create_dir_all(folders.join("7")).unwrap();
        let mut removals = Removals::default();
        removals.remove(dir.path(), &[7, 8], &log);
        assert_eq!(removals.kept, BTreeSet::from([7]));
        assert_eq!(removals.removed, BTreeSet::from([8]), "8 had no folder");
        std::fs::remove_dir_all(in_the_way).unwrap();
        removals.retry(dir.path(), &log);
        assert!(removals.kept.is_empty());
        assert_eq!(removals.removed, BTreeSet::from([7, 8]));
        assert!(!folders.join("7").exists());
    }
}
