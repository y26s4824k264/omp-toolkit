//! Zero-token spontaneous experience distillation engine.
//!
//! Captures high-signal operational patterns passively inside existing tool executions
//! across all 17 MCP clients without extra LLM turns:
//! 1. **Command failure -> fix recovery (`experience_signals`)**:
//!    - 1st failure->fix saves a draft signal (redacted; secrets never stored).
//!    - Repeat failure emits a single-line `experience_hint` (`[omp-exp] Previously fixed by: ...`).
//!    - Rule-of-Two (`occurrences >= 2`) promotes a concise `source = 'auto'` workflow memory
//!      and a `verified_cmd` entry surfaced as a compact 1-line summary in `SessionStart`.
//! 2. **Co-edit & hotspot graph (`co_edit_edges`)**:
//!    - Silently boosts `repo_index(search)` / `repo_index(map)` tie-breaking with 0 extra prompt bytes.
//!    - Surfaces high-confidence co-edited siblings (`weight >= 2.0`) in `repo_index(blast_radius)`.
//! 3. **ROI self-pruning (`maintain_roi`)**:
//!    - Tracks `injected_count` vs `useful_count` and automatically demotes noisy auto memories
//!      (`injected_count >= 10 && useful_count == 0`) to `importance = 0.35`.
//!
//! Set `OMP_DISABLE_AUTO_EXPERIENCE=1` to disable all capture, hints, priors, and maintenance.

use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

use regex::Regex;
use rusqlite::params;
use serde_json::{Value, json};

use crate::{
    memory,
    output_budget::slice_utf8,
    path_guard::canonicalize_clean,
    read_ledger::short_blake3,
    redact::redact_secrets,
};

const MAX_LAST_FAILED_ENTRIES: usize = 128;
const LAST_FAILED_TTL: Duration = Duration::from_secs(600);
const RECENT_EDITS_TTL: Duration = Duration::from_secs(900);
const MAX_RECENT_EDITS_PER_BANK: usize = 16;
const MAX_SIGNALS_PER_BANK: i64 = 200;
const MAX_CO_EDIT_EDGES_PER_BANK: i64 = 500;
const MAX_CO_EDIT_WEIGHT: f64 = 50.0;
const CO_EDIT_NEIGHBOR_MIN_WEIGHT: f64 = 2.0;

#[derive(Debug, Clone)]
struct LastFailedCommand {
    raw_cmd: String,
    fingerprint: String,
    short_error: String,
    hinted_memory_id: Option<i64>,
    hinted_fix_cmd: Option<String>,
    failed_at: Instant,
}

static LAST_FAILED: LazyLock<Mutex<HashMap<(String, String), LastFailedCommand>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

type RecentEditMap = HashMap<String, Vec<(String, Instant)>>;

static RECENT_EDITS: LazyLock<Mutex<RecentEditMap>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

static ABS_PATH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:/[A-Za-z0-9_.\-/]+|[A-Za-z]:\\[A-Za-z0-9_.\-\\]+)").expect("abs path regex")
});
static LINE_COL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r":\d+(?::\d+)*").expect("line col regex"));
static HEX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b0x[0-9a-fA-F]+\b").expect("hex regex"));
static UUID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}\b")
        .expect("uuid regex")
});
static NUM_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b\d+\b").expect("num regex"));

/// Returns `true` when `OMP_DISABLE_AUTO_EXPERIENCE` is set to `1`, `true`, or `yes`.
pub fn is_disabled() -> bool {
    std::env::var("OMP_DISABLE_AUTO_EXPERIENCE")
        .ok()
        .is_some_and(|v| {
            let t = v.trim();
            t == "1" || t.eq_ignore_ascii_case("true") || t.eq_ignore_ascii_case("yes")
        })
}

/// Clear in-memory caches between isolated unit tests.
#[cfg(test)]
pub(crate) fn clear_in_memory_state() {
    if let Ok(mut map) = LAST_FAILED.lock() {
        map.clear();
    }
    if let Ok(mut map) = RECENT_EDITS.lock() {
        map.clear();
    }
}

/// Split a shell command into tokens respecting simple quotes, stopping at command separators.
fn split_first_command_tokens(cmd: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = cmd.chars().peekable();

    while let Some(ch) = chars.next() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else if ch == '\\'
                && q == '"'
                && let Some(next) = chars.next()
            {
                cur.push(next);
            } else {
                cur.push(ch);
            }
            continue;
        }
        match ch {
            '\'' | '"' => {
                quote = Some(ch);
            }
            '\\' => {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            }
            ';' | '|' | '&' | '\n' | '\r' => {
                if !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                }
                break;
            }
            c if c.is_ascii_whitespace() => {
                if !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                    if tokens.len() >= 12 {
                        break;
                    }
                }
            }
            _ => cur.push(ch),
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

fn is_env_assignment(tok: &str) -> bool {
    let Some((key, _)) = tok.split_once('=') else {
        return false;
    };
    !key.is_empty()
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !key.chars().next().is_some_and(|c| c.is_ascii_digit())
}

/// Normalize a developer command into a stable command family (e.g. `cargo clippy`, `git status`, `pytest`).
/// Returns `None` for trivial navigation/inspection commands so noise is never stored.
pub fn normalize_cmd_family(cmd: &str) -> Option<String> {
    let tokens = split_first_command_tokens(cmd.trim());
    if tokens.is_empty() {
        return None;
    }

    let mut idx = 0usize;
    while idx < tokens.len() {
        let t = tokens[idx].as_str();
        if t == "env" || t == "sudo" || t == "time" || t == "nice" || t == "nohup" {
            idx += 1;
            continue;
        }
        if is_env_assignment(t) {
            idx += 1;
            continue;
        }
        break;
    }
    if idx >= tokens.len() {
        return None;
    }

    let raw_bin = tokens[idx].as_str();
    let bin = Path::new(raw_bin)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(raw_bin)
        .trim_end_matches(".exe")
        .to_ascii_lowercase();

    // Handle `python -m pytest` / `python3 -m mypy`
    if matches!(bin.as_str(), "python" | "python3") {
        if tokens.get(idx + 1).map(String::as_str) == Some("-m")
            && let Some(module) = tokens.get(idx + 2)
        {
            let m = module.to_ascii_lowercase();
            if matches!(
                m.as_str(),
                "pytest" | "mypy" | "ruff" | "unittest" | "flake8" | "black" | "pip" | "build"
            ) {
                return Some(m);
            }
        }
        return None;
    }

    const TWO_WORD_BINS: &[&str] = &[
        "cargo", "npm", "pnpm", "yarn", "bun", "go", "git", "docker", "podman", "uv", "pip",
        "pip3", "poetry", "dotnet", "swift", "flutter", "kubectl", "terraform",
    ];
    const SINGLE_WORD_BINS: &[&str] = &[
        "make",
        "just",
        "cmake",
        "gradle",
        "gradlew",
        "mvn",
        "pytest",
        "mypy",
        "ruff",
        "eslint",
        "tsc",
        "vitest",
        "jest",
        "rustc",
        "clang",
        "gcc",
        "xcodebuild",
        "ninja",
        "bazel",
        "buck2",
        "zig",
        "mix",
        "bundle",
        "rspec",
        "phpunit",
        "composer",
    ];

    if TWO_WORD_BINS.contains(&bin.as_str()) {
        let mut sub_idx = idx + 1;
        while sub_idx < tokens.len() {
            let tok = tokens[sub_idx].as_str();
            if tok == "-C" || tok == "--manifest-path" || tok == "--prefix" || tok == "-f" {
                sub_idx += 2;
                continue;
            }
            if tok.starts_with('-') {
                sub_idx += 1;
                continue;
            }
            let sub = tok.to_ascii_lowercase();
            if !sub.is_empty() && sub.len() <= 32 {
                return Some(format!("{bin} {sub}"));
            }
            break;
        }
        return Some(bin);
    }

    if SINGLE_WORD_BINS.contains(&bin.as_str()) {
        return Some(bin);
    }

    None
}

fn is_safe_persistable_command(cmd: &str) -> bool {
    let trimmed = cmd.trim();
    if trimmed.is_empty() || trimmed.len() > 220 || trimmed.contains('\n') || trimmed.contains('\r')
    {
        return false;
    }
    if redact_secrets(trimmed, ".env").count > 0 {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    for bad in [
        "authorization:",
        "bearer ",
        "password=",
        "passwd=",
        "token=",
        "secret=",
        "api_key=",
        "apikey=",
        "private_key",
        "-----begin ",
    ] {
        if lower.contains(bad) {
            return false;
        }
    }
    true
}

/// Extract a normalized `(fingerprint, short_redacted_error)` from command failure output.
pub fn error_fingerprint(cmd_family: &str, output: &str) -> Option<(String, String)> {
    let mut fallback: Option<&str> = None;
    let mut chosen: Option<&str> = None;

    for raw_line in output.lines().take(120) {
        let line = raw_line.trim();
        if line.len() < 4 {
            continue;
        }
        if fallback.is_none() {
            fallback = Some(line);
        }
        let lower = line.to_ascii_lowercase();
        if lower.contains("error")
            || lower.contains("failed")
            || lower.contains("panic")
            || lower.contains("cannot")
            || lower.contains("not found")
            || lower.contains("unknown")
            || lower.contains("unrecognized")
            || lower.contains("denied")
            || lower.contains("invalid")
            || lower.contains("unexpected")
            || lower.contains("traceback")
            || lower.contains("exception")
        {
            chosen = Some(line);
            break;
        }
    }

    let line = chosen.or(fallback)?;
    let redacted = redact_secrets(line, ".env").text;
    let short_error = slice_utf8(redacted.trim(), 100).to_owned();

    let s = UUID_RE.replace_all(&redacted, "<uuid>");
    let s = HEX_RE.replace_all(&s, "<hex>");
    let s = LINE_COL_RE.replace_all(&s, ":<n>");
    let s = ABS_PATH_RE.replace_all(&s, "<path>");
    let s = NUM_RE.replace_all(&s, "<n>");
    let normalized = s
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    if normalized.is_empty() {
        return None;
    }
    let fp = short_blake3(format!("{cmd_family}\0{normalized}").as_bytes());
    Some((fp, short_error))
}

/// Observe a shell execution outcome.
///
/// - On failure (`exit_code != 0`, not timed out): looks up prior fixes for `(bank, fingerprint)`
///   and returns a 1-line `experience_hint` if a known fix exists.
/// - On success (`exit_code == 0`): if a recent failure in the same command family was fixed by
///   a different safe command, persists/increments the draft signal and promotes via Rule-of-Two.
pub fn observe_shell_outcome(
    root: &Path,
    command: &str,
    exit_code: Option<i32>,
    timed_out: bool,
    output: &str,
) -> Option<String> {
    if is_disabled() || timed_out {
        return None;
    }
    let code = exit_code?;
    let family = normalize_cmd_family(command)?;
    let canonical = canonicalize_clean(root).unwrap_or_else(|_| root.to_path_buf());
    let bank = memory::project_bank(&canonical);
    let trimmed_cmd = command.trim();

    if code != 0 {
        let (fp, short_err) = error_fingerprint(&family, output)?;
        let lookup = lookup_cmd_fix(&bank, &fp);
        let (hint, hinted_memory_id, hinted_fix_cmd) = match lookup {
            Some((winning_cmd, promoted_id)) if winning_cmd != trimmed_cmd => {
                if let Some(mid) = promoted_id {
                    memory::record_memory_injections(&[mid]);
                }
                let msg = format!("[omp-exp] Previously fixed by: `{winning_cmd}`");
                (Some(msg), promoted_id, Some(winning_cmd))
            }
            _ => (None, None, None),
        };

        if let Ok(mut map) = LAST_FAILED.lock() {
            if map.len() >= MAX_LAST_FAILED_ENTRIES {
                map.retain(|_, v| v.failed_at.elapsed() <= LAST_FAILED_TTL);
                if map.len() >= MAX_LAST_FAILED_ENTRIES {
                    map.clear();
                }
            }
            map.insert(
                (bank, family),
                LastFailedCommand {
                    raw_cmd: trimmed_cmd.to_owned(),
                    fingerprint: fp,
                    short_error: short_err,
                    hinted_memory_id,
                    hinted_fix_cmd,
                    failed_at: Instant::now(),
                },
            );
        }
        return hint;
    }

    // Success path: pop any recent failure in the same command family.
    let prior = LAST_FAILED
        .lock()
        .ok()
        .and_then(|mut map| map.remove(&(bank.clone(), family.clone())));

    let failed = prior?;
    if failed.failed_at.elapsed() > LAST_FAILED_TTL {
        return None;
    }
    if trimmed_cmd == failed.raw_cmd.trim() || !is_safe_persistable_command(trimmed_cmd) {
        return None;
    }

    let matched_hint = failed.hinted_fix_cmd.as_deref() == Some(trimmed_cmd);
    if matched_hint && let Some(mid) = failed.hinted_memory_id {
        memory::record_memory_useful(mid);
    }

    let _ = record_cmd_fix_and_maybe_promote(
        &canonical,
        &bank,
        &family,
        &failed.fingerprint,
        &failed.short_error,
        trimmed_cmd,
        matched_hint && failed.hinted_memory_id.is_none(),
    );
    None
}

fn lookup_cmd_fix(bank: &str, fingerprint: &str) -> Option<(String, Option<i64>)> {
    let conn = memory::open_ro_existing()?;
    let (payload_json, promoted_id): (String, Option<i64>) = conn
        .query_row(
            "SELECT payload_json, promoted_memory_id
             FROM experience_signals
             WHERE bank = ?1 AND signal_kind = 'cmd_fix' AND fingerprint = ?2",
            params![bank, fingerprint],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok()?;
    let val: Value = serde_json::from_str(&payload_json).ok()?;
    let cmd = val.get("winning_cmd").and_then(Value::as_str)?.trim();
    if cmd.is_empty() {
        return None;
    }
    Some((cmd.to_owned(), promoted_id))
}

fn record_cmd_fix_and_maybe_promote(
    canonical_root: &Path,
    bank: &str,
    family: &str,
    fingerprint: &str,
    short_error: &str,
    winning_cmd: &str,
    credit_newly_promoted_useful: bool,
) -> anyhow::Result<()> {
    let (conn, _) = memory::open_rw()?;
    let now = memory::now_epoch_secs();
    let payload = json!({
        "family": family,
        "winning_cmd": winning_cmd,
        "short_error": short_error,
    })
    .to_string();

    conn.execute(
        "INSERT INTO experience_signals
            (bank, signal_kind, fingerprint, payload_json, occurrences, promoted_memory_id, created_at, updated_at)
         VALUES (?1, 'cmd_fix', ?2, ?3, 1, NULL, ?4, ?4)
         ON CONFLICT(bank, signal_kind, fingerprint) DO UPDATE SET
            payload_json = excluded.payload_json,
            occurrences = experience_signals.occurrences + 1,
            updated_at = excluded.updated_at",
        params![bank, fingerprint, &payload, now],
    )?;

    let occurrences: i64 = conn.query_row(
        "SELECT occurrences FROM experience_signals
         WHERE bank = ?1 AND signal_kind = 'cmd_fix' AND fingerprint = ?2",
        params![bank, fingerprint],
        |r| r.get(0),
    )?;

    // Cap unpromoted drafts per bank to keep SQLite small.
    let _ = conn.execute(
        "DELETE FROM experience_signals
         WHERE bank = ?1 AND promoted_memory_id IS NULL AND id NOT IN (
             SELECT id FROM experience_signals
             WHERE bank = ?1
             ORDER BY occurrences DESC, updated_at DESC
             LIMIT ?2
         )",
        params![bank, MAX_SIGNALS_PER_BANK],
    );
    drop(conn);

    // Rule-of-Two promotion: only promote once verified >= 2 times.
    if occurrences >= 2 {
        let title = format!("Verified {family} command");
        let content = format!(
            "Use `{winning_cmd}` (auto-verified {occurrences}x after: {short_error})."
        );
        let mem_id = memory::upsert_auto_memory(
            canonical_root,
            &title,
            &content,
            "workflow",
            &["auto-exp", "verified-cmd"],
            &[],
            0.78,
        )?;

        if credit_newly_promoted_useful {
            memory::record_memory_injections(&[mem_id]);
            memory::record_memory_useful(mem_id);
        }

        let (conn2, _) = memory::open_rw()?;
        let _ = conn2.execute(
            "UPDATE experience_signals
             SET promoted_memory_id = ?1, updated_at = ?2
             WHERE bank = ?3 AND signal_kind = 'cmd_fix' AND fingerprint = ?4",
            params![mem_id, now, bank, fingerprint],
        );

        let verified_payload = json!({
            "family": family,
            "cmd": winning_cmd,
            "occurrences": occurrences,
        })
        .to_string();
        let _ = conn2.execute(
            "INSERT INTO experience_signals
                (bank, signal_kind, fingerprint, payload_json, occurrences, promoted_memory_id, created_at, updated_at)
             VALUES (?1, 'verified_cmd', ?2, ?3, ?4, ?5, ?6, ?6)
             ON CONFLICT(bank, signal_kind, fingerprint) DO UPDATE SET
                payload_json = excluded.payload_json,
                occurrences = excluded.occurrences,
                promoted_memory_id = excluded.promoted_memory_id,
                updated_at = excluded.updated_at",
            params![bank, family, &verified_payload, occurrences, mem_id, now],
        );
    }
    Ok(())
}

fn normalize_rel_path(raw: &str) -> String {
    raw.trim()
        .replace('\\', "/")
        .trim_start_matches("./")
        .to_owned()
}

/// Record edited workspace-relative file paths into the project's `co_edit_edges` graph.
/// Combines files edited together in one call with recently edited files (15-min window).
pub fn record_co_edits(root: &Path, rel_paths: &[String]) {
    if is_disabled() || rel_paths.is_empty() {
        return;
    }
    let canonical = canonicalize_clean(root).unwrap_or_else(|_| root.to_path_buf());
    let bank = memory::project_bank(&canonical);

    let mut batch: Vec<String> = Vec::new();
    let mut batch_seen: HashSet<String> = HashSet::new();
    for raw in rel_paths {
        let norm = normalize_rel_path(raw);
        if !norm.is_empty() && !norm.starts_with('/') && !norm.starts_with("..") && batch_seen.insert(norm.clone()) {
            batch.push(norm);
        }
    }
    if batch.is_empty() {
        return;
    }

    // Collect recently edited files without holding the mutex during SQLite I/O.
    let now_inst = Instant::now();
    let combined_peers: Vec<String> = {
        let mut guard = match RECENT_EDITS.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let list = guard.entry(bank.clone()).or_default();
        list.retain(|(_, ts)| ts.elapsed() <= RECENT_EDITS_TTL);

        let mut peers: Vec<String> = list.iter().map(|(p, _)| p.clone()).collect();
        for p in &batch {
            if !peers.contains(p) {
                peers.push(p.clone());
            }
            if let Some(existing) = list.iter_mut().find(|(ep, _)| ep == p) {
                existing.1 = now_inst;
            } else {
                list.push((p.clone(), now_inst));
            }
        }
        if list.len() > MAX_RECENT_EDITS_PER_BANK {
            list.sort_by_key(|(_, ts)| *ts);
            let drop_n = list.len() - MAX_RECENT_EDITS_PER_BANK;
            list.drain(0..drop_n);
        }
        peers
    };

    let Ok((mut conn, _)) = memory::open_rw() else {
        return;
    };
    let now_epoch = memory::now_epoch_secs();
    let Ok(tx) = conn.transaction() else {
        return;
    };

    // Self-edges track per-file edit hotspot frequency.
    for f in &batch {
        let _ = tx.execute(
            "INSERT INTO co_edit_edges (bank, file_a, file_b, weight, updated_at)
             VALUES (?1, ?2, ?2, 1.0, ?3)
             ON CONFLICT(bank, file_a, file_b) DO UPDATE SET
                weight = MIN(co_edit_edges.weight + 1.0, ?4),
                updated_at = excluded.updated_at",
            params![&bank, f, now_epoch, MAX_CO_EDIT_WEIGHT],
        );
    }

    // Pairwise unordered edges (file_a < file_b) where at least one endpoint is in `batch`.
    let mut emitted_pairs: HashSet<(String, String)> = HashSet::new();
    for b_file in &batch {
        for peer in &combined_peers {
            if b_file == peer {
                continue;
            }
            let (a, b) = if b_file < peer {
                (b_file.clone(), peer.clone())
            } else {
                (peer.clone(), b_file.clone())
            };
            if emitted_pairs.insert((a.clone(), b.clone())) {
                let _ = tx.execute(
                    "INSERT INTO co_edit_edges (bank, file_a, file_b, weight, updated_at)
                     VALUES (?1, ?2, ?3, 1.0, ?4)
                     ON CONFLICT(bank, file_a, file_b) DO UPDATE SET
                        weight = MIN(co_edit_edges.weight + 1.0, ?5),
                        updated_at = excluded.updated_at",
                    params![&bank, &a, &b, now_epoch, MAX_CO_EDIT_WEIGHT],
                );
            }
        }
    }

    // Prune excess edges per bank to stay strictly bounded.
    let _ = tx.execute(
        "DELETE FROM co_edit_edges
         WHERE bank = ?1 AND rowid NOT IN (
             SELECT rowid FROM co_edit_edges
             WHERE bank = ?1
             ORDER BY weight DESC, updated_at DESC
             LIMIT ?2
         )",
        params![&bank, MAX_CO_EDIT_EDGES_PER_BANK],
    );
    let _ = tx.commit();
}

/// Fast read-only lookup of subtle per-file experience priors (`0.0..=0.18`) for `repo_index`.
/// Adds 0 bytes to prompt output and returns empty map when disabled or DB/table is absent.
pub fn file_priors(root: &Path) -> HashMap<String, f64> {
    if is_disabled() {
        return HashMap::new();
    }
    let Ok(canonical) = canonicalize_clean(root) else {
        return HashMap::new();
    };
    let Some(conn) = memory::open_ro_existing() else {
        return HashMap::new();
    };
    let bank = memory::project_bank(&canonical);
    let Ok(mut stmt) = conn.prepare(
        "SELECT file_a, file_b, weight FROM co_edit_edges WHERE bank = ?1",
    ) else {
        return HashMap::new();
    };
    let Ok(rows) = stmt.query_map(params![&bank], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, f64>(2)?,
        ))
    }) else {
        return HashMap::new();
    };

    let mut raw_weights: HashMap<String, f64> = HashMap::new();
    for row in rows.flatten() {
        let (a, b, w) = row;
        if a == b {
            *raw_weights.entry(a).or_insert(0.0) += w;
        } else {
            *raw_weights.entry(a).or_insert(0.0) += w;
            *raw_weights.entry(b).or_insert(0.0) += w;
        }
    }

    raw_weights
        .into_iter()
        .map(|(f, w)| {
            let bonus = (0.04 * (1.0 + w).ln()).clamp(0.0, 0.18);
            (f, bonus)
        })
        .collect()
}

/// Fast read-only lookup of high-confidence co-edited sibling files (`weight >= 2.0`)
/// not already present in `exclude`.
pub fn co_edited_neighbors(
    root: &Path,
    changed_files: &[String],
    exclude: &HashSet<String>,
    limit: usize,
) -> Vec<(String, f64)> {
    if is_disabled() || changed_files.is_empty() || limit == 0 {
        return Vec::new();
    }
    let Ok(canonical) = canonicalize_clean(root) else {
        return Vec::new();
    };
    let Some(conn) = memory::open_ro_existing() else {
        return Vec::new();
    };
    let bank = memory::project_bank(&canonical);
    let changed_set: HashSet<String> = changed_files
        .iter()
        .map(|f| normalize_rel_path(f))
        .filter(|f| !f.is_empty())
        .collect();
    if changed_set.is_empty() {
        return Vec::new();
    }

    let Ok(mut stmt) = conn.prepare(
        "SELECT file_a, file_b, weight
         FROM co_edit_edges
         WHERE bank = ?1 AND file_a != file_b AND weight >= ?2",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map(params![&bank, CO_EDIT_NEIGHBOR_MIN_WEIGHT], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, f64>(2)?,
        ))
    }) else {
        return Vec::new();
    };

    let mut scores: HashMap<String, f64> = HashMap::new();
    for row in rows.flatten() {
        let (a, b, w) = row;
        if changed_set.contains(&a) && !exclude.contains(&b) && !changed_set.contains(&b) {
            *scores.entry(b).or_insert(0.0) += w;
        } else if changed_set.contains(&b) && !exclude.contains(&a) && !changed_set.contains(&a) {
            *scores.entry(a).or_insert(0.0) += w;
        }
    }

    let mut out: Vec<(String, f64)> = scores.into_iter().collect();
    out.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });
    out.truncate(limit);
    out
}

/// Fast read-only query returning promoted (`occurrences >= 2`) verified commands for `SessionStart`.
pub fn top_verified_commands(root: &Path, limit: usize) -> Vec<(String, String)> {
    if is_disabled() || limit == 0 {
        return Vec::new();
    }
    let Ok(canonical) = canonicalize_clean(root) else {
        return Vec::new();
    };
    let Some(conn) = memory::open_ro_existing() else {
        return Vec::new();
    };
    let bank = memory::project_bank(&canonical);
    let Ok(mut stmt) = conn.prepare(
        "SELECT fingerprint, payload_json
         FROM experience_signals
         WHERE bank = ?1 AND signal_kind = 'verified_cmd' AND occurrences >= 2
         ORDER BY occurrences DESC, updated_at DESC
         LIMIT ?2",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map(params![&bank, limit as i64], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    }) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for row in rows.flatten() {
        let (family, payload_json) = row;
        if let Ok(v) = serde_json::from_str::<Value>(&payload_json)
            && let Some(cmd) = v.get("cmd").and_then(Value::as_str).map(str::trim)
            && !cmd.is_empty()
        {
            out.push((family, cmd.to_owned()));
        }
    }
    out
}

/// Demote noisy auto memories (`source = 'auto'`, `injected_count >= 10`, `useful_count == 0`)
/// to `importance = 0.35` so they drop out of top recall slots until pruned.
/// Never creates `memory.sqlite` if absent.
pub fn maintain_roi(root: &Path) -> usize {
    if is_disabled() {
        return 0;
    }
    let Ok(canonical) = canonicalize_clean(root) else {
        return 0;
    };
    let Some(conn) = memory::open_rw_existing() else {
        return 0;
    };
    let bank = memory::project_bank(&canonical);
    conn.execute(
        "UPDATE memories
         SET importance = 0.35
         WHERE bank = ?1
           AND source = 'auto'
           AND injected_count >= 10
           AND useful_count = 0
           AND importance > 0.35",
        params![&bank],
    )
    .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::{MEMORY_ENV_LOCK, MemoryInput};
    use std::fs;

    #[test]
    fn normalize_cmd_family_handles_env_wrappers_and_ignores_noise() {
        assert_eq!(
            normalize_cmd_family("PATH=\"/usr/bin:/bin\" cargo clippy --no-deps"),
            Some("cargo clippy".into())
        );
        assert_eq!(
            normalize_cmd_family("git -C /tmp/repo status --short"),
            Some("git status".into())
        );
        assert_eq!(
            normalize_cmd_family("python3 -m pytest tests/test_api.py"),
            Some("pytest".into())
        );
        assert_eq!(normalize_cmd_family("ls -la"), None);
        assert_eq!(normalize_cmd_family("rg foo src/"), None);
    }

    #[test]
    fn command_fail_fix_rule_of_two_hints_promotes_and_tracks_useful() -> anyhow::Result<()> {
        let _guard = MEMORY_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_in_memory_state();
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path().join("proj");
        fs::create_dir_all(&repo)?;
        let db = tmp.path().join("mem.sqlite");
        unsafe {
            std::env::set_var("OMP_MEMORY_DB", &db);
            std::env::remove_var("OMP_DISABLE_AUTO_EXPERIENCE");
        }

        let err_out = "error: vendored crate crates/vendor/jaq-core/src/lib.rs:42:9 warning";

        // 1st failure -> no hint yet
        let h1 = observe_shell_outcome(&repo, "cargo clippy", Some(101), false, err_out);
        assert!(h1.is_none(), "expected no hint on 1st failure: {h1:?}");

        // 1st fix -> saved as draft (occurrences=1), NOT promoted to auto memory yet
        assert!(
            observe_shell_outcome(&repo, "cargo clippy --no-deps", Some(0), false, "ok").is_none()
        );
        let stats1 = memory::execute(MemoryInput {
            action: "stats".into(),
            root: Some(repo.clone()),
            ..Default::default()
        })?;
        assert_eq!(stats1["draft_signals"], 1, "{stats1}");
        assert_eq!(stats1["auto_memories"], 0, "{stats1}");
        assert!(top_verified_commands(&repo, 3).is_empty());

        // 2nd identical failure (different line number!) -> emits 1-line hint
        let err_out_2 = "error: vendored crate crates/vendor/jaq-core/src/lib.rs:99:1 warning";
        let h2 = observe_shell_outcome(&repo, "cargo clippy", Some(101), false, err_out_2);
        assert_eq!(
            h2.as_deref(),
            Some("[omp-exp] Previously fixed by: `cargo clippy --no-deps`")
        );

        // 2nd fix -> Rule-of-Two promotes auto memory + verified_cmd + credits useful_count
        observe_shell_outcome(&repo, "cargo clippy --no-deps", Some(0), false, "ok");
        let stats2 = memory::execute(MemoryInput {
            action: "stats".into(),
            root: Some(repo.clone()),
            ..Default::default()
        })?;
        assert_eq!(stats2["auto_memories"], 1, "{stats2}");
        assert_eq!(stats2["total_useful_hits"], 1, "{stats2}");
        let verified = top_verified_commands(&repo, 3);
        assert_eq!(
            verified,
            vec![("cargo clippy".to_owned(), "cargo clippy --no-deps".to_owned())]
        );

        unsafe {
            std::env::remove_var("OMP_MEMORY_DB");
        }
        clear_in_memory_state();
        Ok(())
    }

    #[test]
    fn secret_bearing_commands_are_never_persisted() -> anyhow::Result<()> {
        let _guard = MEMORY_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_in_memory_state();
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path().join("proj");
        fs::create_dir_all(&repo)?;
        let db = tmp.path().join("mem.sqlite");
        unsafe {
            std::env::set_var("OMP_MEMORY_DB", &db);
            std::env::remove_var("OMP_DISABLE_AUTO_EXPERIENCE");
        }

        observe_shell_outcome(&repo, "cargo test", Some(1), false, "error: auth failed");
        observe_shell_outcome(
            &repo,
            "API_KEY=ghp_1234567890abcdefghijklmnopqrstuvwxyz cargo test",
            Some(0),
            false,
            "ok",
        );
        assert!(!db.exists(), "secret command must never create or write DB");

        unsafe {
            std::env::remove_var("OMP_MEMORY_DB");
        }
        clear_in_memory_state();
        Ok(())
    }

    #[test]
    fn co_edit_edges_priors_neighbors_and_kill_switch() -> anyhow::Result<()> {
        let _guard = MEMORY_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_in_memory_state();
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path().join("proj");
        fs::create_dir_all(&repo)?;
        let db = tmp.path().join("mem.sqlite");
        unsafe {
            std::env::set_var("OMP_MEMORY_DB", &db);
            std::env::remove_var("OMP_DISABLE_AUTO_EXPERIENCE");
        }

        // First co-edit (weight=1.0): boosts file_priors but below Rule-of-Two neighbor threshold (2.0)
        record_co_edits(&repo, &["src/beta.rs".into(), "src/shared.rs".into()]);
        let priors = file_priors(&repo);
        assert!(priors.get("src/beta.rs").copied().unwrap_or(0.0) > 0.0);
        assert!(
            co_edited_neighbors(&repo, &["src/shared.rs".into()], &HashSet::new(), 5).is_empty()
        );

        // Second co-edit (weight=2.0): surfaces in co_edited_neighbors
        record_co_edits(&repo, &["src/beta.rs".into(), "src/shared.rs".into()]);
        let neighbors = co_edited_neighbors(&repo, &["src/shared.rs".into()], &HashSet::new(), 5);
        assert_eq!(neighbors.len(), 1);
        assert_eq!(neighbors[0].0, "src/beta.rs");
        assert!(neighbors[0].1 >= 2.0);

        // Kill switch disables priors & neighbors cleanly
        unsafe {
            std::env::set_var("OMP_DISABLE_AUTO_EXPERIENCE", "1");
        }
        assert!(file_priors(&repo).is_empty());
        assert!(
            co_edited_neighbors(&repo, &["src/shared.rs".into()], &HashSet::new(), 5).is_empty()
        );

        unsafe {
            std::env::remove_var("OMP_DISABLE_AUTO_EXPERIENCE");
            std::env::remove_var("OMP_MEMORY_DB");
        }
        clear_in_memory_state();
        Ok(())
    }

    #[test]
    fn maintain_roi_demotes_low_roi_auto_memories_and_spares_manual() -> anyhow::Result<()> {
        let _guard = MEMORY_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_in_memory_state();
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path().join("proj");
        fs::create_dir_all(&repo)?;
        let db = tmp.path().join("mem.sqlite");
        unsafe {
            std::env::set_var("OMP_MEMORY_DB", &db);
            std::env::remove_var("OMP_DISABLE_AUTO_EXPERIENCE");
        }

        // 1 manual memory + 1 auto memory, both with injected_count=12, useful_count=0
        let manual = memory::execute(MemoryInput {
            action: "retain".into(),
            root: Some(repo.clone()),
            title: Some("Manual Note".into()),
            content: Some("Important manual invariant.".into()),
            kind: Some("convention".into()),
            importance: Some(0.85),
            ..Default::default()
        })?;
        let manual_id = manual["id"].as_i64().unwrap();
        let auto_id = memory::upsert_auto_memory(
            &canonicalize_clean(&repo)?,
            "Noisy Auto Rule",
            "Auto rule never used.",
            "workflow",
            &["auto-exp"],
            &[],
            0.80,
        )?;
        {
            let (conn, _) = memory::open_rw()?;
            conn.execute(
                "UPDATE memories SET injected_count = 12, useful_count = 0 WHERE id IN (?1, ?2)",
                params![manual_id, auto_id],
            )?;
        }

        let demoted = maintain_roi(&repo);
        assert_eq!(demoted, 1, "only auto memory should be demoted");

        let audit = memory::execute(MemoryInput {
            action: "audit".into(),
            root: Some(repo.clone()),
            ..Default::default()
        })?;
        assert_eq!(audit["summary"]["low_roi"], 1, "{audit}");
        assert_eq!(audit["low_roi"][0]["title"], "Noisy Auto Rule");
        assert!((audit["low_roi"][0]["importance"].as_f64().unwrap() - 0.35).abs() < 1e-6);

        unsafe {
            std::env::remove_var("OMP_MEMORY_DB");
        }
        clear_in_memory_state();
        Ok(())
    }

    #[test]
    fn legacy_db_without_experience_tables_returns_empty_safely() -> anyhow::Result<()> {
        let _guard = MEMORY_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_in_memory_state();
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path().join("proj");
        fs::create_dir_all(&repo)?;
        let db = tmp.path().join("legacy.sqlite");
        {
            let conn = rusqlite::Connection::open(&db)?;
            conn.execute_batch(
                "CREATE TABLE memories (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    bank TEXT NOT NULL,
                    root_path TEXT,
                    title TEXT NOT NULL,
                    content TEXT NOT NULL,
                    kind TEXT NOT NULL DEFAULT 'fact',
                    tags TEXT NOT NULL DEFAULT '[]',
                    files_json TEXT NOT NULL DEFAULT '[]',
                    file_hashes_json TEXT NOT NULL DEFAULT '{}',
                    importance REAL NOT NULL DEFAULT 0.7,
                    created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL,
                    access_count INTEGER NOT NULL DEFAULT 0,
                    last_accessed_at INTEGER NOT NULL
                );",
            )?;
        }
        unsafe {
            std::env::set_var("OMP_MEMORY_DB", &db);
            std::env::remove_var("OMP_DISABLE_AUTO_EXPERIENCE");
        }

        assert!(file_priors(&repo).is_empty());
        assert!(
            co_edited_neighbors(&repo, &["src/a.rs".into()], &HashSet::new(), 5).is_empty()
        );
        assert!(top_verified_commands(&repo, 3).is_empty());
        assert!(
            observe_shell_outcome(&repo, "cargo test", Some(1), false, "error: oops").is_none()
        );

        unsafe {
            std::env::remove_var("OMP_MEMORY_DB");
        }
        clear_in_memory_state();
        Ok(())
    }
}
