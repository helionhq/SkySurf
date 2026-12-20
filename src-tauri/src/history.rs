//! Recent task history, persisted as JSON.

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

const MAX_ENTRIES: usize = 200;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub id: String,
    pub started_at: i64,
    pub duration_ms: u64,
    pub command: String,
    pub source: String,
    /// "done" | "error" | "stopped" | "ignored"
    pub status: String,
    pub summary: String,
    pub steps: Vec<String>,
    pub model: String,
}

pub struct History {
    path: PathBuf,
    entries: Mutex<Vec<HistoryEntry>>,
}

impl History {
    pub fn open(dir: PathBuf) -> Self {
        let path = dir.join("history.json");
        let entries = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        Self {
            path,
            entries: Mutex::new(entries),
        }
    }

    pub fn list(&self) -> Vec<HistoryEntry> {
        self.entries.lock().clone()
    }

    pub fn push(&self, e: HistoryEntry) {
        let mut entries = self.entries.lock();
        entries.insert(0, e);
        entries.truncate(MAX_ENTRIES);
        self.save(&entries);
    }

    pub fn clear(&self) {
        let mut entries = self.entries.lock();
        entries.clear();
        self.save(&entries);
    }

    fn save(&self, entries: &[HistoryEntry]) {
        if let Some(dir) = self.path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(bytes) = serde_json::to_vec(entries) {
            let tmp = self.path.with_extension("json.tmp");
            if std::fs::write(&tmp, bytes).is_ok() {
                let _ = std::fs::rename(&tmp, &self.path);
            }
        }
    }
}
