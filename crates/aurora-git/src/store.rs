//! The deliveries already handled, kept in a small file so that a redelivery
//! after a restart does nothing twice. The file is replaced atomically: written
//! under a temporary name, flushed, renamed into place.

use std::collections::{HashSet, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

/// How many delivery ids are remembered; the oldest are forgotten first.
const KEEP: usize = 5000;

pub struct Seen {
    path: PathBuf,
    order: VecDeque<String>,
    set: HashSet<String>,
}

impl Seen {
    /// Opens the file; a missing one is an empty store. A file that cannot be
    /// read is an error: starting empty would handle old deliveries again.
    pub fn open(path: &Path) -> Result<Seen, String> {
        let mut seen = Seen {
            path: path.to_path_buf(),
            order: VecDeque::new(),
            set: HashSet::new(),
        };
        match std::fs::read_to_string(path) {
            Ok(text) => {
                let value: Value = serde_json::from_str(&text)
                    .map_err(|e| format!("{} is not valid: {e}", path.display()))?;
                for id in value["delivered"].as_array().into_iter().flatten() {
                    if let Some(id) = id.as_str() {
                        seen.remember(id.to_string());
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
        }
        Ok(seen)
    }

    pub fn contains(&self, id: &str) -> bool {
        self.set.contains(id)
    }

    fn remember(&mut self, id: String) {
        if self.set.insert(id.clone()) {
            self.order.push_back(id);
            while self.order.len() > KEEP {
                if let Some(old) = self.order.pop_front() {
                    self.set.remove(&old);
                }
            }
        }
    }

    /// Records `id` and makes it durable before returning.
    pub fn insert(&mut self, id: &str) -> Result<(), String> {
        self.remember(id.to_string());
        self.save()
    }

    fn save(&self) -> Result<(), String> {
        let text = json!({ "delivered": self.order }).to_string();
        let mut temp = self.path.clone().into_os_string();
        temp.push(".tmp");
        let temp = PathBuf::from(temp);
        let write = || -> std::io::Result<()> {
            let mut file = std::fs::File::create(&temp)?;
            file.write_all(text.as_bytes())?;
            file.sync_all()?;
            std::fs::rename(&temp, &self.path)
        };
        write().map_err(|e| format!("cannot write {}: {e}", self.path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remembers_across_a_reopen_and_forgets_the_oldest() {
        let dir = tempfile::tempdir().expect("a folder");
        let path = dir.path().join("state.json");
        let mut seen = Seen::open(&path).expect("open");
        assert!(!seen.contains("a"));
        seen.insert("a").expect("insert");
        seen.insert("b").expect("insert");
        let again = Seen::open(&path).expect("reopen");
        assert!(again.contains("a") && again.contains("b") && !again.contains("c"));
        assert!(!dir.path().join("state.json.tmp").exists());

        let mut many = Seen::open(&dir.path().join("many.json")).expect("open");
        for n in 0..(KEEP + 3) {
            many.remember(n.to_string());
        }
        assert!(!many.contains("0") && !many.contains("2") && many.contains("3"));
    }

    #[test]
    fn a_damaged_file_is_an_error_not_an_empty_store() {
        let dir = tempfile::tempdir().expect("a folder");
        let path = dir.path().join("state.json");
        std::fs::write(&path, "{not json").expect("write");
        assert!(Seen::open(&path).is_err());
    }
}
