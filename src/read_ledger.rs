//! Session-scoped read deduplication and delta-diff ledger.
//!
//! Tracks `(canonical_path, view_key) -> (file_hash, rendered_hash, rendered_text)`
//! across MCP / `eval` calls so identical re-reads return a tiny `UNCHANGED`
//! capsule instead of re-emitting kilobytes of code, and modified re-reads
//! automatically emit a compact unified diff when smaller than the full view.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use parking_lot::Mutex;
use serde_json::{Value, json};

use crate::diff_util::unified_diff;

const MAX_ENTRIES: usize = 512;
const MAX_STORED_RENDER_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct LedgerKey {
    canonical_path: PathBuf,
    view_key: String,
}

#[derive(Debug, Clone)]
struct LedgerEntry {
    display: String,
    file_hash: String,
    rendered_hash: String,
    rendered_text: String,
    read_count: u32,
    saved_bytes: usize,
    last_read_ms: u64,
    seq: u64,
}

#[derive(Default)]
struct LedgerState {
    entries: HashMap<LedgerKey, LedgerEntry>,
    seq: u64,
    total_saved_bytes: usize,
    total_dedup_hits: u64,
    total_delta_hits: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LedgerOutcome {
    Full(String),
    Unchanged {
        notice: String,
        read_count: u32,
        file_hash: String,
        saved_bytes: usize,
    },
    Delta {
        text: String,
        prev_hash: String,
        new_hash: String,
        saved_bytes: usize,
    },
}

impl LedgerOutcome {
    pub fn into_text(self) -> String {
        match self {
            Self::Full(text) => text,
            Self::Unchanged { notice, .. } => notice,
            Self::Delta { text, .. } => text,
        }
    }
}

#[derive(Default)]
pub struct ReadLedger {
    inner: Mutex<LedgerState>,
}

impl ReadLedger {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a text view (e.g. `code_summary` or `smart_read`) and return either:
    /// - `Unchanged` capsule when `!force` and the rendered output is byte-identical
    ///   to what was already returned in this session;
    /// - `Delta` unified diff when `!force && diff_only` and the diff is strictly
    ///   smaller than 65% of the full rendered output;
    /// - `Full` rendered output otherwise.
    #[allow(clippy::too_many_arguments)]
    pub fn check_and_record_text(
        &self,
        canonical_path: &Path,
        display: &str,
        view_key: &str,
        file_bytes: &[u8],
        rendered: String,
        force: bool,
        diff_only: bool,
    ) -> LedgerOutcome {
        let file_hash = short_blake3(file_bytes);
        let rendered_hash = short_blake3(rendered.as_bytes());
        let now_ms = now_epoch_ms();
        let key = LedgerKey {
            canonical_path: canonical_path.to_path_buf(),
            view_key: view_key.to_owned(),
        };

        let mut state = self.inner.lock();
        state.seq = state.seq.wrapping_add(1);
        let seq = state.seq;

        if !force && let Some(existing) = state.entries.get_mut(&key) {
            if existing.rendered_hash == rendered_hash {
                existing.read_count = existing.read_count.saturating_add(1);
                existing.last_read_ms = now_ms;
                existing.seq = seq;
                let saved = rendered.len();
                let notice = format!(
                    "[UNCHANGED] {display} (blake3:{file_hash}, identical to previous output already in this session, read #{}; saved {saved} bytes). Pass force=true if earlier output was compacted.",
                    existing.read_count
                );
                let net_saved = saved.saturating_sub(notice.len());
                existing.saved_bytes = existing.saved_bytes.saturating_add(net_saved);
                let read_count = existing.read_count;
                state.total_saved_bytes = state.total_saved_bytes.saturating_add(net_saved);
                state.total_dedup_hits = state.total_dedup_hits.saturating_add(1);
                return LedgerOutcome::Unchanged {
                    notice,
                    read_count,
                    file_hash,
                    saved_bytes: net_saved,
                };
            }

            if diff_only && !existing.rendered_text.is_empty() {
                let prev_hash = existing.file_hash.clone();
                let diff = unified_diff(display, &existing.rendered_text, &rendered);
                if !diff.is_empty() {
                    let delta_text = format!(
                        "[UPDATED DIFF] {display} (was blake3:{prev_hash}, now blake3:{file_hash}; pass force=true for full view)\n{diff}"
                    );
                    if delta_text.len() * 100 < rendered.len() * 65 {
                        let net_saved = rendered.len().saturating_sub(delta_text.len());
                        existing.file_hash = file_hash.clone();
                        existing.rendered_hash = rendered_hash;
                        existing.rendered_text = bounded_store_text(&rendered);
                        existing.read_count = existing.read_count.saturating_add(1);
                        existing.saved_bytes = existing.saved_bytes.saturating_add(net_saved);
                        existing.last_read_ms = now_ms;
                        existing.seq = seq;
                        state.total_saved_bytes = state.total_saved_bytes.saturating_add(net_saved);
                        state.total_delta_hits = state.total_delta_hits.saturating_add(1);
                        return LedgerOutcome::Delta {
                            text: delta_text,
                            prev_hash,
                            new_hash: file_hash,
                            saved_bytes: net_saved,
                        };
                    }
                }
            }
        }

        let stored_text = bounded_store_text(&rendered);
        let prev_count = state.entries.get(&key).map_or(0, |e| e.read_count);
        state.entries.insert(
            key,
            LedgerEntry {
                display: display.to_owned(),
                file_hash,
                rendered_hash,
                rendered_text: stored_text,
                read_count: prev_count.saturating_add(1),
                saved_bytes: 0,
                last_read_ms: now_ms,
                seq,
            },
        );
        evict_if_needed(&mut state);
        LedgerOutcome::Full(rendered)
    }

    /// Deduplicate a JSON view (e.g. `code_outline`) when `!force` and unchanged.
    pub fn check_and_record_json(
        &self,
        canonical_path: &Path,
        display: &str,
        view_key: &str,
        file_bytes: &[u8],
        value: Value,
        force: bool,
    ) -> Value {
        let serialized = serde_json::to_string(&value).unwrap_or_default();
        let file_hash = short_blake3(file_bytes);
        let rendered_hash = short_blake3(serialized.as_bytes());
        let now_ms = now_epoch_ms();
        let key = LedgerKey {
            canonical_path: canonical_path.to_path_buf(),
            view_key: view_key.to_owned(),
        };

        let mut state = self.inner.lock();
        state.seq = state.seq.wrapping_add(1);
        let seq = state.seq;

        if !force
            && let Some(existing) = state.entries.get_mut(&key)
            && existing.rendered_hash == rendered_hash
        {
            existing.read_count = existing.read_count.saturating_add(1);
            existing.last_read_ms = now_ms;
            existing.seq = seq;
            let read_count = existing.read_count;
            let compact = json!({
                "unchanged": true,
                "path": display,
                "blake3": file_hash,
                "read_count": read_count,
                "saved_bytes": serialized.len(),
                "hint": "Identical to previous output already in this session; pass force=true if earlier output was compacted."
            });
            let compact_len = serde_json::to_string(&compact).map_or(140, |s| s.len());
            let net_saved = serialized.len().saturating_sub(compact_len);
            existing.saved_bytes = existing.saved_bytes.saturating_add(net_saved);
            state.total_saved_bytes = state.total_saved_bytes.saturating_add(net_saved);
            state.total_dedup_hits = state.total_dedup_hits.saturating_add(1);
            return compact;
        }

        let prev_count = state.entries.get(&key).map_or(0, |e| e.read_count);
        state.entries.insert(
            key,
            LedgerEntry {
                display: display.to_owned(),
                file_hash,
                rendered_hash,
                rendered_text: String::new(),
                read_count: prev_count.saturating_add(1),
                saved_bytes: 0,
                last_read_ms: now_ms,
                seq,
            },
        );
        evict_if_needed(&mut state);
        value
    }

    /// Invalidate all cached views for `canonical_path` after a write tool edits it.
    pub fn invalidate_path(&self, canonical_path: &Path) {
        let mut state = self.inner.lock();
        state
            .entries
            .retain(|k, _| k.canonical_path != canonical_path);
    }

    /// Summary statistics for diagnostics / `smart_read(ledger_action="status")`.
    pub fn status(&self) -> Value {
        let state = self.inner.lock();
        let mut items: Vec<(&LedgerKey, &LedgerEntry)> = state.entries.iter().collect();
        items.sort_by_key(|a| std::cmp::Reverse(a.1.seq));
        let recent: Vec<Value> = items
            .into_iter()
            .take(25)
            .map(|(k, e)| {
                json!({
                    "path": e.display,
                    "view": k.view_key,
                    "blake3": e.file_hash,
                    "read_count": e.read_count,
                    "saved_bytes": e.saved_bytes,
                })
            })
            .collect();
        json!({
            "tracked_views": state.entries.len(),
            "max_views": MAX_ENTRIES,
            "total_dedup_hits": state.total_dedup_hits,
            "total_delta_hits": state.total_delta_hits,
            "total_saved_bytes": state.total_saved_bytes,
            "recent": recent,
        })
    }

    /// Clear all ledger entries, returning how many entries were cleared.
    pub fn clear(&self) -> usize {
        let mut state = self.inner.lock();
        let count = state.entries.len();
        state.entries.clear();
        count
    }
}

pub fn short_blake3(bytes: &[u8]) -> String {
    let hex = blake3::hash(bytes).to_hex();
    hex.as_str()[..16].to_owned()
}

fn bounded_store_text(rendered: &str) -> String {
    if rendered.len() <= MAX_STORED_RENDER_BYTES {
        rendered.to_owned()
    } else {
        String::new()
    }
}

fn evict_if_needed(state: &mut LedgerState) {
    while state.entries.len() > MAX_ENTRIES {
        let oldest = state
            .entries
            .iter()
            .min_by_key(|(_, entry)| entry.seq)
            .map(|(k, _)| k.clone());
        let Some(key) = oldest else {
            break;
        };
        state.entries.remove(&key);
    }
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unchanged_force_delta_rewrite_and_invalidate_lifecycle() {
        let ledger = ReadLedger::new();
        let p = Path::new("/repo/src/demo.rs");
        let mut lines = Vec::new();
        for i in 1..=60 {
            lines.push(format!("{i}: fn item_{i}() {{ let x = {i}; }}"));
        }
        let v1 = lines.join("\n");

        // 1. First read returns full text
        let out1 = ledger.check_and_record_text(p, "src/demo.rs", "summary:default", v1.as_bytes(), v1.clone(), false, true);
        assert!(matches!(out1, LedgerOutcome::Full(ref s) if s == &v1));

        // 2. Identical re-read returns tiny UNCHANGED capsule
        let out2 = ledger.check_and_record_text(p, "src/demo.rs", "summary:default", v1.as_bytes(), v1.clone(), false, true);
        match out2 {
            LedgerOutcome::Unchanged {
                notice,
                read_count,
                saved_bytes,
                ..
            } => {
                assert_eq!(read_count, 2);
                assert!(notice.contains("[UNCHANGED] src/demo.rs"));
                assert!(notice.contains("force=true"));
                assert!(saved_bytes > 500);
            }
            other => panic!("expected Unchanged, got {other:?}"),
        }

        // 3. force=true bypasses cache and returns full text
        let out3 = ledger.check_and_record_text(p, "src/demo.rs", "summary:default", v1.as_bytes(), v1.clone(), true, true);
        assert!(matches!(out3, LedgerOutcome::Full(ref s) if s == &v1));

        // 4. Small edit returns compact delta diff
        let mut lines_v2 = lines.clone();
        lines_v2[25] = "26: fn item_26() { let x = 9999; }".to_owned();
        let v2 = lines_v2.join("\n");
        let out4 = ledger.check_and_record_text(p, "src/demo.rs", "summary:default", v2.as_bytes(), v2.clone(), false, true);
        match out4 {
            LedgerOutcome::Delta {
                text, saved_bytes, ..
            } => {
                assert!(text.contains("[UPDATED DIFF] src/demo.rs"));
                assert!(text.contains("-26: fn item_26() { let x = 26; }"));
                assert!(text.contains("+26: fn item_26() { let x = 9999; }"));
                assert!(saved_bytes > 200);
            }
            other => panic!("expected Delta, got {other:?}"),
        }

        // 5. Large rewrite falls back to Full
        let v3: String = (1..=60)
            .map(|i| format!("{i}: completely_different_symbol_{i}({i});"))
            .collect::<Vec<_>>()
            .join("\n");
        let out5 = ledger.check_and_record_text(p, "src/demo.rs", "summary:default", v3.as_bytes(), v3.clone(), false, true);
        assert!(matches!(out5, LedgerOutcome::Full(ref s) if s == &v3));

        // 6. Invalidate forces next identical read to return Full again
        ledger.invalidate_path(p);
        let out6 = ledger.check_and_record_text(p, "src/demo.rs", "summary:default", v3.as_bytes(), v3.clone(), false, true);
        assert!(matches!(out6, LedgerOutcome::Full(_)));

        let stats = ledger.status();
        assert_eq!(stats["total_dedup_hits"], 1);
        assert_eq!(stats["total_delta_hits"], 1);
    }

    #[test]
    fn json_dedup_returns_compact_unchanged_object() {
        let ledger = ReadLedger::new();
        let p = Path::new("/repo/src/lib.rs");
        let payload = json!({
            "path": "src/lib.rs",
            "count": 2,
            "items": [
                {"name": "alpha", "kind": "function", "start_line": 1, "end_line": 10},
                {"name": "beta", "kind": "function", "start_line": 12, "end_line": 25}
            ]
        });
        let first = ledger.check_and_record_json(p, "src/lib.rs", "outline:default", b"fn alpha(){}", payload.clone(), false);
        assert_eq!(first["count"], 2);
        let second = ledger.check_and_record_json(p, "src/lib.rs", "outline:default", b"fn alpha(){}", payload.clone(), false);
        assert_eq!(second["unchanged"], true);
        assert_eq!(second["read_count"], 2);
        let forced = ledger.check_and_record_json(p, "src/lib.rs", "outline:default", b"fn alpha(){}", payload, true);
        assert_eq!(forced["count"], 2);
    }
}
