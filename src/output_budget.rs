//! Shared UTF-8-safe inline output budgeting and local spill-file storage.
//!
//! Keeps MCP tool responses safely under host inline thresholds (e.g. Antigravity's
//! ~10 KB disk-spill threshold) while preserving full output on disk with bounded
//! FIFO rotation for on-demand inspection.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde_json::{Value, json};

/// Default inline UTF-8 byte ceiling (safely under ~10 KB host spill thresholds).
pub const DEFAULT_INLINE_MAX_BYTES: usize = 8_500;
const MAX_SPILL_FILE_BYTES: usize = 4 * 1024 * 1024;
const MAX_SPILL_FILES: usize = 300;
const MAX_SPILL_FILES_HARD_CAP: usize = 1_000;
const MIN_SPILL_PROTECT_SECS: u64 = 120;

static SPILL_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone)]
pub struct BudgetedOutput {
    pub text: String,
    pub truncated: bool,
    pub total_bytes: usize,
    pub spill_path: Option<PathBuf>,
}

/// Return the local cache directory for `omp-toolkit` spill logs.
pub fn spills_dir() -> Option<PathBuf> {
    if let Ok(custom) = std::env::var("OMP_TOOLKIT_CACHE_DIR") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed).join("spills"));
        }
    }
    #[cfg(target_os = "windows")]
    let base = std::env::var_os("LOCALAPPDATA")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    #[cfg(not(target_os = "windows"))]
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")));

    base.map(|dir| dir.join("omp-toolkit").join("spills"))
}

/// Truncate `text` safely on UTF-8 char and line boundaries if it exceeds `max_bytes`.
/// When truncated, writes the full output (capped at 4 MiB) to a spill file and appends
/// a notice pointing to the saved file path.
pub fn truncate_or_spill(text: &str, max_bytes: usize, label: &str) -> BudgetedOutput {
    let total_bytes = text.len();
    if total_bytes <= max_bytes {
        return BudgetedOutput {
            text: text.to_owned(),
            truncated: false,
            total_bytes,
            spill_path: None,
        };
    }

    let spill_path = write_spill_file(text, label);
    let notice = match &spill_path {
        Some(path) => format!(
            "\n... [truncated: showed {{SHOWN}} of {total_bytes} bytes; full output saved to {}]",
            path.display()
        ),
        None => format!("\n... [truncated: showed {{SHOWN}} of {total_bytes} bytes]"),
    };
    let reserved = notice.len() + 16;
    let body_budget = max_bytes.saturating_sub(reserved);
    let body = slice_utf8_on_line(text, body_budget);
    let shown = body.len();
    let final_notice = notice.replace("{SHOWN}", &shown.to_string());
    let mut out = String::with_capacity(body.len() + final_notice.len());
    out.push_str(body);
    out.push_str(&final_notice);
    if out.len() > max_bytes {
        out = slice_utf8(out.as_str(), max_bytes).to_owned();
    }

    BudgetedOutput {
        text: out,
        truncated: true,
        total_bytes,
        spill_path,
    }
}

/// Cap a plain-text MCP response to `max_bytes`, spilling full content to disk on overflow.
pub fn budget_text_response(text: String, max_bytes: usize, label: &str) -> String {
    if text.len() <= max_bytes {
        return text;
    }
    truncate_or_spill(&text, max_bytes, label).text
}

/// Cap a JSON MCP response to `max_bytes` of final serialized UTF-8 bytes while
/// guaranteeing the returned string is valid JSON and preserving the full pretty-printed
/// payload on disk when spilled.
pub fn budget_json_response(value: &Value, max_bytes: usize, label: &str) -> String {
    let pretty = serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".to_owned());
    if pretty.len() <= max_bytes {
        return pretty;
    }
    let compact = serde_json::to_string(value).unwrap_or_else(|_| pretty.clone());
    if compact.len() <= max_bytes {
        return compact;
    }

    let spill_path = write_spill_file(&pretty, label);
    let spill_str = spill_path.as_ref().map(|p| p.display().to_string());

    // Prefer shrinking a dominant string field (`output`, `diff`, `text`) in place so callers
    // still receive structured metadata alongside a valid JSON object.
    if let Some(obj) = value.as_object()
        && let Some((field_key, orig_text)) = ["output", "diff", "text"]
            .into_iter()
            .filter_map(|k| obj.get(k).and_then(Value::as_str).map(|s| (k, s)))
            .max_by_key(|(_, s)| s.len())
        && orig_text.len() > 128
    {
        let mut base = obj.clone();
        base.insert("response_truncated".into(), json!(true));
        base.insert("total_response_bytes".into(), json!(pretty.len()));
        if let Some(ref sp) = spill_str {
            base.insert("spill_path".into(), json!(sp));
        }
        let suffix = match &spill_str {
            Some(sp) => format!("\n... [truncated; full response saved to {sp}]"),
            None => "\n... [truncated]".to_owned(),
        };

        let build_candidate = |prefix_bytes: usize| -> String {
            let mut candidate = base.clone();
            let prefix = slice_utf8_on_line(orig_text, prefix_bytes);
            let mut body = String::with_capacity(prefix.len() + suffix.len());
            body.push_str(prefix);
            body.push_str(&suffix);
            candidate.insert(field_key.into(), Value::String(body));
            serde_json::to_string(&Value::Object(candidate)).unwrap_or_default()
        };

        let empty_try = build_candidate(0);
        if empty_try.len() <= max_bytes {
            let mut lo = 0usize;
            let mut hi = orig_text.len();
            let mut best = empty_try;
            while lo <= hi {
                let mid = lo + (hi - lo) / 2;
                let serialized = build_candidate(mid);
                if serialized.len() <= max_bytes {
                    best = serialized;
                    lo = mid.saturating_add(1);
                } else {
                    if mid == 0 {
                        break;
                    }
                    hi = mid - 1;
                }
            }
            return best;
        }
    }

    // Generic fallback wrapper guaranteed to remain valid JSON <= max_bytes.
    let build_wrapper = |preview_bytes: usize| -> String {
        let preview = slice_utf8_on_line(&pretty, preview_bytes);
        let mut map = serde_json::Map::new();
        map.insert("truncated".into(), json!(true));
        map.insert("total_bytes".into(), json!(pretty.len()));
        if let Some(ref sp) = spill_str {
            map.insert("spill_path".into(), json!(sp));
        }
        map.insert(
            "hint".into(),
            json!("Full response spilled to disk; inspect with read_file(StartLine, EndLine) or eval."),
        );
        map.insert("preview".into(), Value::String(preview.to_owned()));
        serde_json::to_string(&Value::Object(map)).unwrap_or_else(|_| r#"{"truncated":true}"#.into())
    };

    let min_try = build_wrapper(0);
    if min_try.len() > max_bytes {
        let minimal = match &spill_str {
            Some(sp) => json!({ "truncated": true, "total_bytes": pretty.len(), "spill_path": sp }),
            None => json!({ "truncated": true, "total_bytes": pretty.len() }),
        };
        let s = serde_json::to_string(&minimal).unwrap_or_else(|_| r#"{"truncated":true}"#.into());
        return if s.len() <= max_bytes {
            s
        } else {
            r#"{"truncated":true}"#.to_owned()
        };
    }

    let mut lo = 0usize;
    let mut hi = pretty.len().min(max_bytes);
    let mut best = min_try;
    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        let serialized = build_wrapper(mid);
        if serialized.len() <= max_bytes {
            best = serialized;
            lo = mid.saturating_add(1);
        } else {
            if mid == 0 {
                break;
            }
            hi = mid - 1;
        }
    }
    best
}

/// Slice `text` to at most `max_bytes` bytes on a valid UTF-8 char boundary.
pub fn slice_utf8(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn slice_utf8_on_line(text: &str, max_bytes: usize) -> &str {
    let slice = slice_utf8(text, max_bytes);
    if let Some(nl) = slice.rfind('\n')
        && nl >= (max_bytes * 6) / 10
    {
        return &slice[..nl];
    }
    slice
}

fn sanitize_label(label: &str) -> String {
    let mut out = String::with_capacity(label.len().min(32));
    for ch in label.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch);
            if out.len() >= 32 {
                break;
            }
        }
    }
    if out.is_empty() {
        "output".to_owned()
    } else {
        out
    }
}

fn write_spill_file(text: &str, label: &str) -> Option<PathBuf> {
    let dir = spills_dir()?;
    fs::create_dir_all(&dir).ok()?;
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let seq = SPILL_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = format!(
        "{ts}-{}-{seq}-{}.log",
        std::process::id(),
        sanitize_label(label)
    );
    let path = dir.join(file_name);
    let to_write = slice_utf8(text, MAX_SPILL_FILE_BYTES);
    fs::write(&path, to_write).ok()?;
    rotate_spills(&dir);
    Some(path)
}

fn rotate_spills(dir: &Path) {
    rotate_spills_with_limits(
        dir,
        MAX_SPILL_FILES,
        MAX_SPILL_FILES_HARD_CAP,
        Duration::from_secs(MIN_SPILL_PROTECT_SECS),
    );
}

fn rotate_spills_with_limits(
    dir: &Path,
    soft_cap: usize,
    hard_cap: usize,
    protect_window: Duration,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(SystemTime, PathBuf)> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let path = e.path();
            if path.extension().and_then(|s| s.to_str()) != Some("log") {
                return None;
            }
            let modified = e.metadata().ok()?.modified().ok().unwrap_or(UNIX_EPOCH);
            Some((modified, path))
        })
        .collect();
    if files.len() <= soft_cap {
        return;
    }
    files.sort_by_key(|(modified, _)| *modified);
    let now = SystemTime::now();
    let mut remaining = files.len();
    for (modified, path) in files {
        if remaining <= soft_cap {
            break;
        }
        let is_recent = now
            .duration_since(modified)
            .map(|age| age < protect_window)
            .unwrap_or(true);
        if remaining > hard_cap || !is_recent {
            let _ = fs::remove_file(path);
            remaining -= 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_short_output_without_spill() {
        let res = truncate_or_spill("hello world", 100, "test");
        assert!(!res.truncated);
        assert_eq!(res.text, "hello world");
        assert!(res.spill_path.is_none());
    }

    #[test]
    fn truncates_multibyte_utf8_safely_and_spills() {
        let line = "你好世界-rust-omp-toolkit-line\n";
        let big = line.repeat(200);
        let res = truncate_or_spill(&big, 500, "utf8-test");
        assert!(res.truncated);
        assert!(res.text.len() <= 500);
        assert!(res.text.contains("truncated:"));
        let spill = res.spill_path.expect("spill path created");
        assert!(spill.exists());
        let saved = fs::read_to_string(&spill).unwrap();
        assert_eq!(saved, big);
        let _ = fs::remove_file(spill);
    }

    #[test]
    fn budget_json_response_handles_pretty_compact_and_escaped_spill() {
        // 1. Small JSON passes through pretty-printed untouched
        let small = json!({ "ok": true, "count": 3 });
        let out_small = budget_json_response(&small, 500, "small");
        assert!(out_small.contains('\n'), "small JSON should stay pretty");
        assert_eq!(serde_json::from_str::<Value>(&out_small).unwrap(), small);

        // 2. Heavy newline/quote payload that expands past max_bytes when JSON-escaped
        let raw_output = "\"line\" with \\n and 中文\n".repeat(400);
        let heavy = json!({ "exit_code": 0, "output": raw_output });
        let limit = 1_200;
        let out_heavy = budget_json_response(&heavy, limit, "heavy-json");
        assert!(
            out_heavy.len() <= limit,
            "serialized len {} exceeded limit {limit}",
            out_heavy.len()
        );
        let parsed: Value = serde_json::from_str(&out_heavy).expect("must be valid JSON");
        assert_eq!(parsed["response_truncated"], true);
        let spill = PathBuf::from(parsed["spill_path"].as_str().expect("spill_path"));
        assert!(spill.is_file());
        let saved: Value = serde_json::from_str(&fs::read_to_string(&spill).unwrap()).unwrap();
        assert_eq!(saved["output"], heavy["output"]);
        let _ = fs::remove_file(spill);

        // 3. Large array payload falls back to valid JSON wrapper <= limit
        let list = json!({ "items": (0..200).map(|i| json!({ "id": i, "name": format!("sym_{i}") })).collect::<Vec<_>>() });
        let out_list = budget_json_response(&list, 1_000, "heavy-list");
        assert!(out_list.len() <= 1_000, "len {}", out_list.len());
        let parsed_list: Value = serde_json::from_str(&out_list).expect("valid wrapper JSON");
        assert_eq!(parsed_list["truncated"], true);
        if let Some(sp) = parsed_list["spill_path"].as_str() {
            let _ = fs::remove_file(sp);
        }
    }

    #[test]
    fn rotate_spills_protects_recent_files_under_burst() {
        let tmp = tempfile::tempdir().unwrap();
        for i in 0..8 {
            fs::write(tmp.path().join(format!("burst-{i}.log")), "payload").unwrap();
        }
        // Soft cap 3, hard cap 6, protect window 120s: recent files stay up to hard cap 6.
        rotate_spills_with_limits(tmp.path(), 3, 6, Duration::from_secs(120));
        let count_after_burst = fs::read_dir(tmp.path()).unwrap().count();
        assert_eq!(count_after_burst, 6);

        // With 0s protect window, rotation trims down to soft cap 3.
        rotate_spills_with_limits(tmp.path(), 3, 6, Duration::ZERO);
        let count_after_expiry = fs::read_dir(tmp.path()).unwrap().count();
        assert_eq!(count_after_expiry, 3);
    }
}
