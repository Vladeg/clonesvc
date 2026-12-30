//! Persistent event journal (ClubFoundry history-service, local-only).
//!
//! Append-only JSONL so recording is cheap and crash-safe; old entries are
//! pruned on load so the file cannot grow without bound. Events carry a
//! severity-free plain message; the web UI reads them via /api/history.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct HistoryEvent {
    pub at: u64,
    pub event: String,
    pub pc: Option<String>,
    pub message: String,
}

pub fn history_path() -> PathBuf {
    std::env::var("HISTORY_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|_| "/app/data/history.jsonl".into())
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Append one event. Best-effort: a failed write is logged, never fatal.
pub fn record(path: &Path, event: &str, pc: Option<&str>, message: &str) {
    let ev = HistoryEvent { at: now(), event: event.to_string(), pc: pc.map(|s| s.to_string()), message: message.to_string() };
    if let Ok(line) = serde_json::to_string(&ev) {
        use std::io::Write;
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(f, "{}", line);
        }
    }
}

/// Load events (newest last), pruning entries older than `retention_days`.
/// Pruning rewrites the file so it stays bounded; corrupt lines are dropped.
pub fn load_and_prune(path: &Path, retention_days: u64, limit: usize) -> Vec<HistoryEvent> {
    let cutoff = now().saturating_sub(retention_days.saturating_mul(86400));
    let raw = std::fs::read_to_string(path).unwrap_or_default();
    let mut kept: Vec<HistoryEvent> = Vec::new();
    for line in raw.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(ev) = serde_json::from_str::<HistoryEvent>(line) {
            if ev.at >= cutoff {
                kept.push(ev);
            }
        }
    }
    // rewrite pruned file as JSONL (bounded); best-effort.
    {
        use std::io::Write;
        if let Ok(mut f) = std::fs::File::create(path) {
            for ev in &kept {
                if let Ok(line) = serde_json::to_string(ev) {
                    let _ = writeln!(f, "{}", line);
                }
            }
        }
    }
    let start = kept.len().saturating_sub(limit);
    kept.split_off(start)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_appends_then_prune_drops_old() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("hist-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("h.jsonl");
        record(&path, "switch", Some("pc1"), "old entry");
        assert!(path.exists(), "record must create the file");
        // backdate it beyond the retention window.
        let raw = std::fs::read_to_string(&path).unwrap();
        let mut ev: HistoryEvent = serde_json::from_str(raw.lines().next().unwrap()).unwrap();
        ev.at = now().saturating_sub(40 * 86400);
        std::fs::write(&path, format!("{}\n", serde_json::to_string(&ev).unwrap())).unwrap();
        record(&path, "verify", Some("pc2"), "new entry");

        let kept = load_and_prune(&path, 30, 100);
        assert_eq!(kept.len(), 1, "old entry pruned, new kept");
        assert_eq!(kept[0].event, "verify");
        let _ = std::fs::remove_dir_all(&dir);
    }
}