//! Cross-session project & global knowledge memory (`memory`), inspired by `mnemopi`.
//!
//! Pure-Rust SQLite + FTS5 storage (zero ONNX/Node/GPU dependencies) with:
//! - Project-isolated (`project:<hash>`) and global (`global`) banks
//! - Identifier splitting (`camelCase`, `snake_case`), English morphological stemming, and CJK tokenization
//! - Hybrid BM25 × importance × recency recall
//! - Automatic `blake3` staleness verification on attached source files (`stale_files` / `missing_files`)

use std::{
    collections::{BTreeMap, HashSet},
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail, ensure};
use rmcp::schemars::{self, JsonSchema};
use rusqlite::{Connection, OpenFlags, params};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    path_guard::{display_relative, resolve_file_in_root, resolve_root},
    read_ledger::short_blake3,
    repo_index::db::split_identifier_tokens,
};

const VALID_KINDS: &[&str] = &[
    "architecture",
    "convention",
    "pitfall",
    "decision",
    "workflow",
    "fact",
];

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct MemoryInput {
    /// `retain`|`recall`|`list`|`edit`|`forget`|`stats`|`audit`|`prune`|`export`.
    pub action: String,
    /// Absolute project root.
    #[serde(default)]
    pub root: Option<PathBuf>,
    /// `"project"`|`"project_and_global"`|`"global"`.
    #[serde(default)]
    pub scope: Option<String>,
    /// Memory ID (`edit`/`forget`).
    #[serde(default)]
    pub id: Option<i64>,
    /// Unique title (upserts on `retain`).
    #[serde(default)]
    pub title: Option<String>,
    /// Knowledge note (`retain`/`edit`).
    #[serde(default)]
    pub content: Option<String>,
    /// `architecture`|`convention`|`pitfall`|`decision`|`workflow`|`fact`.
    #[serde(default)]
    pub kind: Option<String>,
    /// Tags.
    #[serde(default)]
    pub tags: Option<Vec<String>>,
    /// Tag filter.
    #[serde(default)]
    pub tag: Option<String>,
    /// Relative paths tracked via `blake3`.
    #[serde(default)]
    pub files: Option<Vec<String>>,
    /// `0.0..=1.0` (default `0.7`).
    #[serde(default)]
    pub importance: Option<f64>,
    /// Recall query.
    #[serde(default)]
    pub query: Option<String>,
    /// Max items.
    #[serde(default)]
    pub limit: Option<usize>,
    /// For `prune`: `true` deletes (default `false` preview).
    #[serde(default)]
    pub apply: Option<bool>,
    /// Memory IDs to prune.
    #[serde(default)]
    pub ids: Option<Vec<i64>>,
    /// Unused-age days (`audit`/`prune`).
    #[serde(default)]
    pub older_than_days: Option<u64>,
    /// Prune notes with all tracked files missing.
    #[serde(default)]
    pub prune_missing: Option<bool>,
    /// Prune notes with stale files (default `false`).
    #[serde(default)]
    pub prune_stale: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct MemoryBrief {
    pub id: i64,
    pub kind: String,
    pub title: String,
    pub snippet: String,
    pub stale: bool,
}

#[derive(Debug, Clone, Default)]
pub struct ProjectMemorySummary {
    pub items: Vec<MemoryBrief>,
    pub total_count: usize,
    pub stale_count: usize,
}

/// Resolve the SQLite database path for `memory`.
pub fn memory_db_path() -> PathBuf {
    if let Ok(custom) = std::env::var("OMP_MEMORY_DB") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    if let Ok(custom) = std::env::var("OMP_TOOLKIT_CACHE_DIR") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).join("memory.sqlite");
        }
    }
    #[cfg(target_os = "windows")]
    let base = std::env::var_os("LOCALAPPDATA")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    #[cfg(not(target_os = "windows"))]
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(std::env::temp_dir);

    base.join("omp-toolkit").join("memory.sqlite")
}

pub fn project_bank(canonical_root: &Path) -> String {
    let hash = short_blake3(canonical_root.to_string_lossy().as_bytes());
    format!("project:{hash}")
}

pub(crate) fn open_rw() -> Result<(Connection, PathBuf)> {
    let path = memory_db_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create memory DB directory {}", parent.display()))?;
    }
    let conn = Connection::open(&path)
        .with_context(|| format!("open memory DB {}", path.display()))?;
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;
         CREATE TABLE IF NOT EXISTS memories (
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
             last_accessed_at INTEGER NOT NULL,
             UNIQUE(bank, title)
         );
         CREATE INDEX IF NOT EXISTS idx_memories_bank ON memories(bank);
         CREATE INDEX IF NOT EXISTS idx_memories_kind ON memories(kind);
         CREATE VIRTUAL TABLE IF NOT EXISTS memories_fts USING fts5(
             mem_id UNINDEXED,
             bank UNINDEXED,
             title,
             content,
             tags,
             split_tokens,
             tokenize = 'unicode61 remove_diacritics 2'
         );
         CREATE TABLE IF NOT EXISTS experience_signals (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             bank TEXT NOT NULL,
             signal_kind TEXT NOT NULL,
             fingerprint TEXT NOT NULL,
             payload_json TEXT NOT NULL,
             occurrences INTEGER NOT NULL DEFAULT 1,
             promoted_memory_id INTEGER,
             created_at INTEGER NOT NULL,
             updated_at INTEGER NOT NULL,
             UNIQUE(bank, signal_kind, fingerprint)
         );
         CREATE INDEX IF NOT EXISTS idx_exp_signals_bank_kind
             ON experience_signals(bank, signal_kind, occurrences DESC, updated_at DESC);
         CREATE TABLE IF NOT EXISTS co_edit_edges (
             bank TEXT NOT NULL,
             file_a TEXT NOT NULL,
             file_b TEXT NOT NULL,
             weight REAL NOT NULL DEFAULT 1.0,
             updated_at INTEGER NOT NULL,
             PRIMARY KEY(bank, file_a, file_b)
         );
         CREATE INDEX IF NOT EXISTS idx_co_edit_bank_weight
             ON co_edit_edges(bank, weight DESC, updated_at DESC);",
    )?;
    ensure_memory_columns(&conn)?;
    Ok((conn, path))
}

fn ensure_memory_columns(conn: &Connection) -> Result<()> {
    let mut stmt = conn.prepare("PRAGMA table_info(memories)")?;
    let cols: HashSet<String> = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .filter_map(std::result::Result::ok)
        .collect();
    if !cols.contains("source") {
        conn.execute(
            "ALTER TABLE memories ADD COLUMN source TEXT NOT NULL DEFAULT 'manual'",
            [],
        )?;
    }
    if !cols.contains("injected_count") {
        conn.execute(
            "ALTER TABLE memories ADD COLUMN injected_count INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    if !cols.contains("useful_count") {
        conn.execute(
            "ALTER TABLE memories ADD COLUMN useful_count INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    Ok(())
}

pub(crate) fn open_ro_existing() -> Option<Connection> {
    let path = memory_db_path();
    if !path.is_file() {
        return None;
    }
    let conn = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let _ = conn.busy_timeout(Duration::from_millis(150));
    Some(conn)
}

/// Open an existing `memory.sqlite` read-write without creating a new DB file when absent.
pub(crate) fn open_rw_existing() -> Option<Connection> {
    let path = memory_db_path();
    if !path.is_file() {
        return None;
    }
    let conn = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let _ = conn.busy_timeout(Duration::from_millis(80));
    Some(conn)
}

const MAX_AUTO_MEMORIES_PER_BANK: i64 = 12;

/// Upsert an auto-distilled memory entry (`source = 'auto'`), enforcing a strict per-bank cap
/// so spontaneous experience never bloats the project memory bank.
pub(crate) fn upsert_auto_memory(
    canonical_root: &Path,
    title: &str,
    content: &str,
    kind: &str,
    tags: &[&str],
    files: &[String],
    importance: f64,
) -> Result<i64> {
    let (mut conn, _) = open_rw()?;
    let bank = project_bank(canonical_root);
    let root_str = canonical_root.to_string_lossy().into_owned();
    let kind_norm = normalize_kind(Some(kind))?;
    let imp = importance.clamp(0.0, 1.0);
    let tag_vec = normalize_tags(tags.iter().map(|s| (*s).to_owned()).collect());
    let (norm_files, file_hashes) = capture_file_hashes(Some(canonical_root), files);
    let tags_json = serde_json::to_string(&tag_vec)?;
    let files_json = serde_json::to_string(&norm_files)?;
    let hashes_json = serde_json::to_string(&file_hashes)?;
    let now = now_epoch_secs();

    let tx = conn.transaction()?;
    let existing_id: Option<i64> = tx
        .query_row(
            "SELECT id FROM memories WHERE bank = ?1 AND title = ?2",
            params![&bank, title],
            |r| r.get(0),
        )
        .ok();

    let id = if let Some(id) = existing_id {
        tx.execute(
            "UPDATE memories
             SET content = ?1, kind = ?2, tags = ?3, files_json = ?4, file_hashes_json = ?5,
                 importance = ?6, updated_at = ?7, root_path = COALESCE(?8, root_path)
             WHERE id = ?9",
            params![
                content,
                &kind_norm,
                &tags_json,
                &files_json,
                &hashes_json,
                imp,
                now,
                &root_str,
                id,
            ],
        )?;
        tx.execute("DELETE FROM memories_fts WHERE mem_id = ?1", params![id])?;
        id
    } else {
        let auto_count: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM memories WHERE bank = ?1 AND source = 'auto'",
                params![&bank],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if auto_count >= MAX_AUTO_MEMORIES_PER_BANK
            && let Ok(evict_id) = tx.query_row(
                "SELECT id FROM memories
                 WHERE bank = ?1 AND source = 'auto'
                 ORDER BY useful_count ASC, updated_at ASC, id ASC
                 LIMIT 1",
                params![&bank],
                |r| r.get::<_, i64>(0),
            )
        {
            let _ = tx.execute(
                "UPDATE experience_signals SET promoted_memory_id = NULL WHERE promoted_memory_id = ?1",
                params![evict_id],
            );
            let _ = tx.execute("DELETE FROM memories WHERE id = ?1", params![evict_id]);
            let _ = tx.execute("DELETE FROM memories_fts WHERE mem_id = ?1", params![evict_id]);
        }
        tx.execute(
            "INSERT INTO memories
                (bank, root_path, title, content, kind, tags, files_json, file_hashes_json,
                 importance, created_at, updated_at, access_count, last_accessed_at,
                 source, injected_count, useful_count)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10, 0, ?10, 'auto', 0, 0)",
            params![
                &bank,
                &root_str,
                title,
                content,
                &kind_norm,
                &tags_json,
                &files_json,
                &hashes_json,
                imp,
                now,
            ],
        )?;
        tx.last_insert_rowid()
    };

    let split_tokens = build_searchable_tokens(title, content, &tag_vec, &norm_files);
    tx.execute(
        "INSERT INTO memories_fts (mem_id, bank, title, content, tags, split_tokens)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![id, &bank, title, content, tag_vec.join(" "), &split_tokens],
    )?;
    tx.commit()?;
    Ok(id)
}

/// Increment `injected_count` for existing memories without ever creating `memory.sqlite`.
pub(crate) fn record_memory_injections(ids: &[i64]) {
    if ids.is_empty() || crate::experience::is_disabled() {
        return;
    }
    let Some(conn) = open_rw_existing() else {
        return;
    };
    for &id in ids {
        let _ = conn.execute(
            "UPDATE memories SET injected_count = injected_count + 1 WHERE id = ?1",
            params![id],
        );
    }
}

/// Increment `useful_count` when a hinted/injected memory led directly to a verified success.
pub(crate) fn record_memory_useful(id: i64) {
    if crate::experience::is_disabled() {
        return;
    }
    let Some(conn) = open_rw_existing() else {
        return;
    };
    let _ = conn.execute(
        "UPDATE memories SET useful_count = useful_count + 1 WHERE id = ?1",
        params![id],
    );
}

/// Execute a `memory` action synchronously (call via `spawn_blocking` from async handlers).
pub fn execute(input: MemoryInput) -> Result<Value> {
    let action = input.action.trim().to_ascii_lowercase();
    let canonical_root = match &input.root {
        Some(r) => Some(resolve_root(r)?),
        None => None,
    };
    let scope = input
        .scope
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
        .unwrap_or_else(|| {
            if canonical_root.is_some() {
                "project".into()
            } else {
                "global".into()
            }
        });

    let (mut conn, db_path) = open_rw()?;

    match action.as_str() {
        "retain" => action_retain(&mut conn, canonical_root.as_deref(), &scope, input),
        "recall" => action_recall(&conn, canonical_root.as_deref(), &scope, input),
        "list" => action_list(&conn, canonical_root.as_deref(), &scope, input),
        "edit" => action_edit(&mut conn, canonical_root.as_deref(), input),
        "forget" => action_forget(&mut conn, input.id),
        "stats" => action_stats(&conn, &db_path, canonical_root.as_deref()),
        "audit" => action_audit(&conn, canonical_root.as_deref(), &scope, input),
        "prune" => action_prune(&mut conn, canonical_root.as_deref(), &scope, input),
        "export" => action_export(&conn, canonical_root.as_deref(), &scope, input),
        other => bail!(
            "unsupported memory action '{other}'; expected one of: retain, recall, list, edit, forget, stats, audit, prune, export"
        ),
    }
}

fn action_retain(
    conn: &mut Connection,
    root: Option<&Path>,
    scope: &str,
    input: MemoryInput,
) -> Result<Value> {
    let title = input
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .context("`title` is required for memory action='retain'")?
        .to_owned();
    let content = input
        .content
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .context("`content` is required for memory action='retain'")?
        .to_owned();
    let kind = normalize_kind(input.kind.as_deref())?;
    let importance = input.importance.unwrap_or(0.7).clamp(0.0, 1.0);
    let tags = normalize_tags(input.tags.unwrap_or_default());
    let files = input.files.unwrap_or_default();

    let (bank, root_str) = resolve_write_bank(root, scope)?;
    let (norm_files, file_hashes) = capture_file_hashes(root, &files);
    let tags_json = serde_json::to_string(&tags)?;
    let files_json = serde_json::to_string(&norm_files)?;
    let hashes_json = serde_json::to_string(&file_hashes)?;
    let now = now_epoch_secs();

    let tx = conn.transaction()?;
    let existing_id: Option<i64> = tx
        .query_row(
            "SELECT id FROM memories WHERE bank = ?1 AND title = ?2",
            params![&bank, &title],
            |r| r.get(0),
        )
        .ok();

    let (id, updated) = if let Some(id) = existing_id {
        tx.execute(
            "UPDATE memories
             SET content = ?1, kind = ?2, tags = ?3, files_json = ?4, file_hashes_json = ?5,
                 importance = ?6, updated_at = ?7, root_path = COALESCE(?8, root_path)
             WHERE id = ?9",
            params![
                &content,
                &kind,
                &tags_json,
                &files_json,
                &hashes_json,
                importance,
                now,
                root_str.as_deref(),
                id,
            ],
        )?;
        tx.execute("DELETE FROM memories_fts WHERE mem_id = ?1", params![id])?;
        (id, true)
    } else {
        tx.execute(
            "INSERT INTO memories (bank, root_path, title, content, kind, tags, files_json, file_hashes_json, importance, created_at, updated_at, access_count, last_accessed_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10, 0, ?10)",
            params![
                &bank,
                root_str.as_deref(),
                &title,
                &content,
                &kind,
                &tags_json,
                &files_json,
                &hashes_json,
                importance,
                now,
            ],
        )?;
        (tx.last_insert_rowid(), false)
    };

    let split_tokens = build_searchable_tokens(&title, &content, &tags, &norm_files);
    tx.execute(
        "INSERT INTO memories_fts (mem_id, bank, title, content, tags, split_tokens)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![id, &bank, &title, &content, tags.join(" "), &split_tokens],
    )?;
    tx.commit()?;

    Ok(json!({
        "action": "retain",
        "id": id,
        "upserted_existing": updated,
        "bank": bank,
        "title": title,
        "kind": kind,
        "importance": importance,
        "tags": tags,
        "files_tracked": file_hashes.len(),
    }))
}

fn action_edit(conn: &mut Connection, root: Option<&Path>, input: MemoryInput) -> Result<Value> {
    let id = input
        .id
        .context("`id` is required for memory action='edit'")?;
    let row: (String, Option<String>, String, String, String, String, String, String, f64) = conn
        .query_row(
            "SELECT bank, root_path, title, content, kind, tags, files_json, file_hashes_json, importance
             FROM memories WHERE id = ?1",
            params![id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                ))
            },
        )
        .with_context(|| format!("memory id {id} not found"))?;

    let (bank, stored_root, old_title, old_content, old_kind, old_tags_json, old_files_json, old_hashes_json, old_imp) = row;
    let new_title = input
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or(old_title, str::to_owned);
    let new_content = input
        .content
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or(old_content, str::to_owned);
    let new_kind = match input.kind.as_deref() {
        Some(k) => normalize_kind(Some(k))?,
        None => old_kind,
    };
    let new_importance = input.importance.unwrap_or(old_imp).clamp(0.0, 1.0);
    let new_tags: Vec<String> = match input.tags {
        Some(t) => normalize_tags(t),
        None => serde_json::from_str(&old_tags_json).unwrap_or_default(),
    };

    let effective_root: Option<PathBuf> = root
        .map(Path::to_path_buf)
        .or_else(|| stored_root.as_deref().map(PathBuf::from));
    let (new_files, new_hashes): (Vec<String>, BTreeMap<String, String>) = match input.files {
        Some(f) => capture_file_hashes(effective_root.as_deref(), &f),
        None => {
            let old_files: Vec<String> = serde_json::from_str(&old_files_json).unwrap_or_default();
            if effective_root.is_some() && !old_files.is_empty() {
                capture_file_hashes(effective_root.as_deref(), &old_files)
            } else {
                (
                    old_files,
                    serde_json::from_str(&old_hashes_json).unwrap_or_default(),
                )
            }
        }
    };

    let now = now_epoch_secs();
    let tx = conn.transaction()?;
    tx.execute(
        "UPDATE memories
         SET title = ?1, content = ?2, kind = ?3, tags = ?4, files_json = ?5,
             file_hashes_json = ?6, importance = ?7, updated_at = ?8
         WHERE id = ?9",
        params![
            &new_title,
            &new_content,
            &new_kind,
            serde_json::to_string(&new_tags)?,
            serde_json::to_string(&new_files)?,
            serde_json::to_string(&new_hashes)?,
            new_importance,
            now,
            id,
        ],
    )?;
    tx.execute("DELETE FROM memories_fts WHERE mem_id = ?1", params![id])?;
    let split_tokens = build_searchable_tokens(&new_title, &new_content, &new_tags, &new_files);
    tx.execute(
        "INSERT INTO memories_fts (mem_id, bank, title, content, tags, split_tokens)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![id, &bank, &new_title, &new_content, new_tags.join(" "), &split_tokens],
    )?;
    tx.commit()?;

    Ok(json!({
        "action": "edit",
        "id": id,
        "bank": bank,
        "title": new_title,
        "kind": new_kind,
        "importance": new_importance,
        "tags": new_tags,
        "files_tracked": new_hashes.len(),
    }))
}

fn action_forget(conn: &mut Connection, id: Option<i64>) -> Result<Value> {
    let id = id.context("`id` is required for memory action='forget'")?;
    let tx = conn.transaction()?;
    tx.execute("DELETE FROM memories_fts WHERE mem_id = ?1", params![id])?;
    let deleted = tx.execute("DELETE FROM memories WHERE id = ?1", params![id])?;
    tx.commit()?;
    Ok(json!({
        "action": "forget",
        "id": id,
        "deleted": deleted > 0,
    }))
}

fn action_recall(
    conn: &Connection,
    root: Option<&Path>,
    scope: &str,
    input: MemoryInput,
) -> Result<Value> {
    let query = input.query.as_deref().unwrap_or("").trim();
    if query.is_empty() {
        return action_list(conn, root, scope, input);
    }
    let banks = resolve_read_banks(root, scope)?;
    let limit = input.limit.unwrap_or(8).clamp(1, 50);
    let kind_filter = input.kind.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let tag_filter = input.tag.as_deref().map(str::trim).filter(|s| !s.is_empty());

    let query_tokens = expand_query_tokens(query);
    let fts_expr = query_tokens
        .iter()
        .map(|t| format!("\"{}\"*", t.replace('"', "")))
        .collect::<Vec<_>>()
        .join(" OR ");

    let now = now_epoch_secs();
    let mut scored: Vec<(f64, i64, Value)> = Vec::new();

    if !fts_expr.is_empty()
        && let Ok(mut stmt) = conn.prepare(
            "SELECT m.id, m.bank, m.root_path, m.title, m.content, m.kind, m.tags,
                    m.files_json, m.file_hashes_json, m.importance, m.updated_at, m.access_count,
                    bm25(memories_fts)
             FROM memories_fts
             JOIN memories m ON m.id = memories_fts.mem_id
             WHERE memories_fts MATCH ?1
             ORDER BY bm25(memories_fts)
             LIMIT 100",
        )
        && let Ok(rows) = stmt.query_map(params![&fts_expr], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, String>(7)?,
                r.get::<_, String>(8)?,
                r.get::<_, f64>(9)?,
                r.get::<_, i64>(10)?,
                r.get::<_, i64>(11)?,
                r.get::<_, f64>(12).unwrap_or(0.0),
            ))
        })
    {
        for row in rows.flatten() {
            let (id, bank, root_path, title, content, kind, tags_json, files_json, hashes_json, importance, updated_at, access_count, bm25) = row;
            if !banks.contains(&bank) {
                continue;
            }
            if let Some(kf) = kind_filter
                && !kind.eq_ignore_ascii_case(kf)
            {
                continue;
            }
            let tags: Vec<String> = serde_json::from_str(&tags_json).unwrap_or_default();
            if let Some(tf) = tag_filter
                && !tags.iter().any(|t| t.eq_ignore_ascii_case(tf))
            {
                continue;
            }
            let age_days = ((now - updated_at).max(0) as f64) / 86_400.0;
            let recency = 1.0 / (1.0 + age_days / 30.0);
            let bm25_pos = (-bm25).clamp(0.1, 30.0);
            let title_boost = if title.to_ascii_lowercase().contains(&query.to_ascii_lowercase()) {
                1.5
            } else {
                1.0
            };
            let score = bm25_pos * (0.5 + importance) * (0.6 + 0.4 * recency) * title_boost;

            let item = format_memory_row(
                id,
                &bank,
                root,
                root_path.as_deref(),
                &title,
                &content,
                &kind,
                tags,
                &files_json,
                &hashes_json,
                importance,
                updated_at,
                access_count,
                Some((score * 100.0).round() / 100.0),
            );
            scored.push((score, id, item));
        }
    }

    scored.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.1.cmp(&a.1))
    });
    scored.truncate(limit);

    // Bump access_count for recalled memories.
    for (_, id, _) in &scored {
        let _ = conn.execute(
            "UPDATE memories SET access_count = access_count + 1, last_accessed_at = ?1 WHERE id = ?2",
            params![now, id],
        );
    }

    let items: Vec<Value> = scored.into_iter().map(|(_, _, v)| v).collect();
    Ok(json!({
        "action": "recall",
        "query": query,
        "scope": scope,
        "count": items.len(),
        "items": items,
    }))
}

fn action_list(
    conn: &Connection,
    root: Option<&Path>,
    scope: &str,
    input: MemoryInput,
) -> Result<Value> {
    let banks = resolve_read_banks(root, scope)?;
    let limit = input.limit.unwrap_or(15).clamp(1, 100);
    let kind_filter = input.kind.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let tag_filter = input.tag.as_deref().map(str::trim).filter(|s| !s.is_empty());

    let mut stmt = conn.prepare(
        "SELECT id, bank, root_path, title, content, kind, tags, files_json, file_hashes_json,
                importance, updated_at, access_count
         FROM memories
         ORDER BY importance DESC, updated_at DESC",
    )?;
    let mut items = Vec::new();
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, String>(5)?,
            r.get::<_, String>(6)?,
            r.get::<_, String>(7)?,
            r.get::<_, String>(8)?,
            r.get::<_, f64>(9)?,
            r.get::<_, i64>(10)?,
            r.get::<_, i64>(11)?,
        ))
    })?;
    for row in rows {
        let (id, bank, root_path, title, content, kind, tags_json, files_json, hashes_json, importance, updated_at, access_count) = row?;
        if !banks.contains(&bank) {
            continue;
        }
        if let Some(kf) = kind_filter
            && !kind.eq_ignore_ascii_case(kf)
        {
            continue;
        }
        let tags: Vec<String> = serde_json::from_str(&tags_json).unwrap_or_default();
        if let Some(tf) = tag_filter
            && !tags.iter().any(|t| t.eq_ignore_ascii_case(tf))
        {
            continue;
        }
        items.push(format_memory_row(
            id,
            &bank,
            root,
            root_path.as_deref(),
            &title,
            &content,
            &kind,
            tags,
            &files_json,
            &hashes_json,
            importance,
            updated_at,
            access_count,
            None,
        ));
        if items.len() >= limit {
            break;
        }
    }
    Ok(json!({
        "action": "list",
        "scope": scope,
        "count": items.len(),
        "items": items,
    }))
}

fn action_stats(conn: &Connection, db_path: &Path, root: Option<&Path>) -> Result<Value> {
    let total: i64 = conn.query_row("SELECT COUNT(*) FROM memories", [], |r| r.get(0))?;
    let project_bank_opt = root.map(project_bank);
    let project_count: Option<i64> = project_bank_opt.as_deref().map(|bank| {
        conn.query_row(
            "SELECT COUNT(*) FROM memories WHERE bank = ?1",
            params![bank],
            |row| row.get(0),
        )
        .unwrap_or(0)
    });
    let global_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM memories WHERE bank = 'global'",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let mut by_kind = serde_json::Map::new();
    let mut stmt = conn.prepare("SELECT kind, COUNT(*) FROM memories GROUP BY kind ORDER BY COUNT(*) DESC")?;
    for row in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))? {
        let (k, c) = row?;
        by_kind.insert(k, json!(c));
    }

    let (auto_memories, total_injections, total_useful_hits, draft_signals, co_edit_edges) =
        if let Some(bank) = project_bank_opt.as_deref() {
            let (auto_c, inj_c, use_c): (i64, i64, i64) = conn
                .query_row(
                    "SELECT COUNT(CASE WHEN source = 'auto' THEN 1 END),
                            COALESCE(SUM(injected_count), 0),
                            COALESCE(SUM(useful_count), 0)
                     FROM memories WHERE bank = ?1",
                    params![bank],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap_or((0, 0, 0));
            let drafts: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM experience_signals
                     WHERE bank = ?1 AND promoted_memory_id IS NULL AND signal_kind = 'cmd_fix'",
                    params![bank],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            let edges: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM co_edit_edges WHERE bank = ?1 AND file_a != file_b",
                    params![bank],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            (auto_c, inj_c, use_c, drafts, edges)
        } else {
            let (auto_c, inj_c, use_c): (i64, i64, i64) = conn
                .query_row(
                    "SELECT COUNT(CASE WHEN source = 'auto' THEN 1 END),
                            COALESCE(SUM(injected_count), 0),
                            COALESCE(SUM(useful_count), 0)
                     FROM memories",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap_or((0, 0, 0));
            let drafts: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM experience_signals
                     WHERE promoted_memory_id IS NULL AND signal_kind = 'cmd_fix'",
                    [],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            let edges: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM co_edit_edges WHERE file_a != file_b",
                    [],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            (auto_c, inj_c, use_c, drafts, edges)
        };

    Ok(json!({
        "action": "stats",
        "db_path": db_path,
        "total_memories": total,
        "project_memories": project_count,
        "global_memories": global_count,
        "auto_memories": auto_memories,
        "draft_signals": draft_signals,
        "co_edit_edges": co_edit_edges,
        "total_injections": total_injections,
        "total_useful_hits": total_useful_hits,
        "by_kind": by_kind,
    }))
}

struct StoredMemoryRow {
    id: i64,
    bank: String,
    root_path: Option<String>,
    title: String,
    content: String,
    kind: String,
    tags: Vec<String>,
    files: Vec<String>,
    hashes: BTreeMap<String, String>,
    importance: f64,
    updated_at: i64,
    access_count: i64,
    source: String,
    injected_count: i64,
    useful_count: i64,
}

fn load_bank_rows(conn: &Connection, banks: &[String]) -> Result<Vec<StoredMemoryRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, bank, root_path, title, content, kind, tags, files_json, file_hashes_json,
                importance, updated_at, access_count, source, injected_count, useful_count
         FROM memories
         ORDER BY importance DESC, updated_at DESC, id DESC",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, String>(5)?,
            r.get::<_, String>(6)?,
            r.get::<_, String>(7)?,
            r.get::<_, String>(8)?,
            r.get::<_, f64>(9)?,
            r.get::<_, i64>(10)?,
            r.get::<_, i64>(11)?,
            r.get::<_, String>(12)?,
            r.get::<_, i64>(13)?,
            r.get::<_, i64>(14)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (
            id,
            bank,
            root_path,
            title,
            content,
            kind,
            tags_json,
            files_json,
            hashes_json,
            importance,
            updated_at,
            access_count,
            source,
            injected_count,
            useful_count,
        ) = row?;
        if !banks.contains(&bank) {
            continue;
        }
        out.push(StoredMemoryRow {
            id,
            bank,
            root_path,
            title,
            content,
            kind,
            tags: serde_json::from_str(&tags_json).unwrap_or_default(),
            files: serde_json::from_str(&files_json).unwrap_or_default(),
            hashes: serde_json::from_str(&hashes_json).unwrap_or_default(),
            importance,
            updated_at,
            access_count,
            source,
            injected_count,
            useful_count,
        });
    }
    Ok(out)
}

fn compact_snippet(content: &str, max_bytes: usize) -> String {
    let first_line = content.lines().next().unwrap_or("").trim();
    if first_line.len() <= max_bytes {
        first_line.to_owned()
    } else {
        let cut = first_line.floor_char_boundary(max_bytes.saturating_sub(3));
        format!("{}...", &first_line[..cut])
    }
}

fn normalize_rel_file(raw: &str) -> String {
    raw.trim()
        .replace('\\', "/")
        .trim_start_matches("./")
        .to_owned()
}

fn title_token_set(title: &str) -> HashSet<String> {
    expand_query_tokens(title)
        .into_iter()
        .map(|t| t.to_ascii_lowercase())
        .filter(|t| t.chars().count() >= 2)
        .collect()
}

fn jaccard_similarity(a: &HashSet<String>, b: &HashSet<String>) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let inter = a.intersection(b).count();
    if inter == 0 {
        return 0.0;
    }
    let union = a.len() + b.len() - inter;
    (inter as f64) / (union as f64)
}

fn action_audit(
    conn: &Connection,
    root: Option<&Path>,
    scope: &str,
    input: MemoryInput,
) -> Result<Value> {
    let banks = resolve_read_banks(root, scope)?;
    let rows = load_bank_rows(conn, &banks)?;
    let cap = input.limit.unwrap_or(20).clamp(1, 50);
    let older_than_days = input.older_than_days.unwrap_or(30);
    let min_age_secs = (older_than_days as i64).saturating_mul(86_400);
    let now = now_epoch_secs();

    let mut total = 0usize;
    let mut fresh = 0usize;
    let mut stale_total = 0usize;
    let mut missing_total = 0usize;
    let mut unused_old_total = 0usize;
    let mut low_roi_total = 0usize;

    let mut stale_items: Vec<Value> = Vec::new();
    let mut missing_items: Vec<Value> = Vec::new();
    let mut unused_old_items: Vec<Value> = Vec::new();
    let mut low_roi_items: Vec<Value> = Vec::new();

    struct DupInfo {
        id: i64,
        bank: String,
        kind: String,
        title: String,
        tokens: HashSet<String>,
        norm_files: Vec<String>,
    }
    let mut dup_infos: Vec<DupInfo> = Vec::new();

    for row in &rows {
        total += 1;
        let root_buf = root
            .map(Path::to_path_buf)
            .or_else(|| row.root_path.as_deref().map(PathBuf::from));
        let (stale_files, missing_files) = check_file_staleness(root_buf.as_deref(), &row.hashes);
        let is_stale = !stale_files.is_empty();
        let is_missing = !missing_files.is_empty();
        if !is_stale && !is_missing {
            fresh += 1;
        }
        let snippet = compact_snippet(&row.content, 100);
        if is_stale {
            stale_total += 1;
            if stale_items.len() < cap {
                let mut item = json!({
                    "id": row.id,
                    "kind": row.kind,
                    "title": row.title,
                    "importance": row.importance,
                    "updated_at": row.updated_at,
                    "access_count": row.access_count,
                    "stale_files": stale_files,
                    "snippet": snippet,
                });
                if is_missing {
                    item["missing_files"] = json!(missing_files);
                }
                stale_items.push(item);
            }
        }
        if is_missing {
            missing_total += 1;
            if missing_items.len() < cap {
                let all_missing = !row.files.is_empty() && missing_files.len() >= row.files.len();
                missing_items.push(json!({
                    "id": row.id,
                    "kind": row.kind,
                    "title": row.title,
                    "importance": row.importance,
                    "updated_at": row.updated_at,
                    "missing_files": missing_files,
                    "all_files_missing": all_missing,
                    "snippet": snippet,
                }));
            }
        }
        let age_secs = now.saturating_sub(row.updated_at);
        if row.access_count == 0 && age_secs >= min_age_secs && row.importance < 0.85 {
            unused_old_total += 1;
            if unused_old_items.len() < cap {
                unused_old_items.push(json!({
                    "id": row.id,
                    "kind": row.kind,
                    "title": row.title,
                    "importance": row.importance,
                    "age_days": age_secs / 86_400,
                    "snippet": snippet,
                }));
            }
        }
        if row.source == "auto" && row.injected_count >= 10 && row.useful_count == 0 {
            low_roi_total += 1;
            if low_roi_items.len() < cap {
                low_roi_items.push(json!({
                    "id": row.id,
                    "kind": row.kind,
                    "title": row.title,
                    "importance": row.importance,
                    "injected_count": row.injected_count,
                    "useful_count": row.useful_count,
                }));
            }
        }
        if dup_infos.len() < 120 {
            let mut norm_files: Vec<String> =
                row.files.iter().map(|f| normalize_rel_file(f)).collect();
            norm_files.sort();
            norm_files.dedup();
            dup_infos.push(DupInfo {
                id: row.id,
                bank: row.bank.clone(),
                kind: row.kind.clone(),
                title: row.title.clone(),
                tokens: title_token_set(&row.title),
                norm_files,
            });
        }
    }

    let mut dup_total = 0usize;
    let mut duplicates: Vec<Value> = Vec::new();
    let dup_cap = cap.min(20);
    for i in 0..dup_infos.len() {
        for j in (i + 1)..dup_infos.len() {
            let a = &dup_infos[i];
            let b = &dup_infos[j];
            if a.bank != b.bank {
                continue;
            }
            let same_files =
                a.kind == b.kind && !a.norm_files.is_empty() && a.norm_files == b.norm_files;
            let sim = jaccard_similarity(&a.tokens, &b.tokens);
            if same_files || sim >= 0.70 {
                dup_total += 1;
                if duplicates.len() < dup_cap {
                    let reason = if same_files && sim >= 0.70 {
                        "similar_title_and_same_files"
                    } else if same_files {
                        "same_kind_and_files"
                    } else {
                        "similar_title"
                    };
                    duplicates.push(json!({
                        "ids": [a.id, b.id],
                        "titles": [a.title, b.title],
                        "kind": a.kind,
                        "reason": reason,
                        "title_similarity": (sim * 100.0).round() / 100.0,
                    }));
                }
            }
        }
    }

    let mut draft_signals: i64 = 0;
    for bank in &banks {
        draft_signals += conn
            .query_row(
                "SELECT COUNT(*) FROM experience_signals
                 WHERE bank = ?1 AND promoted_memory_id IS NULL AND signal_kind = 'cmd_fix'",
                params![bank],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0);
    }

    Ok(json!({
        "action": "audit",
        "scope": scope,
        "older_than_days": older_than_days,
        "summary": {
            "total": total,
            "fresh": fresh,
            "stale": stale_total,
            "missing": missing_total,
            "unused_old": unused_old_total,
            "low_roi": low_roi_total,
            "draft_signals": draft_signals,
            "duplicate_pairs": dup_total,
        },
        "stale": stale_items,
        "missing": missing_items,
        "unused_old": unused_old_items,
        "low_roi": low_roi_items,
        "duplicates": duplicates,
    }))
}

fn action_prune(
    conn: &mut Connection,
    root: Option<&Path>,
    scope: &str,
    input: MemoryInput,
) -> Result<Value> {
    let explicit_ids: HashSet<i64> = input.ids.unwrap_or_default().into_iter().collect();
    let prune_missing = input.prune_missing.unwrap_or(false);
    let prune_stale = input.prune_stale.unwrap_or(false);
    let older_than_days = input.older_than_days;
    ensure!(
        !explicit_ids.is_empty() || prune_missing || prune_stale || older_than_days.is_some(),
        "memory action='prune' requires at least one criterion: `ids`, `prune_missing: true`, `prune_stale: true`, or `older_than_days`"
    );

    let apply = input.apply.unwrap_or(false);
    let now = now_epoch_secs();
    let banks = resolve_read_banks(root, scope)?;
    let mut candidates: BTreeMap<i64, (String, String, Vec<&'static str>)> = BTreeMap::new();

    if !explicit_ids.is_empty() {
        let mut stmt = conn.prepare("SELECT id, kind, title FROM memories WHERE id = ?1")?;
        let mut sorted_ids: Vec<i64> = explicit_ids.iter().copied().collect();
        sorted_ids.sort_unstable();
        for id in sorted_ids {
            if let Ok((found_id, kind, title)) =
                stmt.query_row(params![id], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                })
            {
                candidates
                    .entry(found_id)
                    .or_insert_with(|| (kind, title, Vec::new()))
                    .2
                    .push("explicit_id");
            }
        }
    }

    if prune_missing || prune_stale || older_than_days.is_some() {
        let rows = load_bank_rows(conn, &banks)?;
        let min_age_secs = older_than_days.map(|d| (d as i64).saturating_mul(86_400));
        for row in &rows {
            let root_buf = root
                .map(Path::to_path_buf)
                .or_else(|| row.root_path.as_deref().map(PathBuf::from));
            let (stale_files, missing_files) =
                check_file_staleness(root_buf.as_deref(), &row.hashes);
            let mut reasons: Vec<&'static str> = Vec::new();
            if prune_missing && !row.files.is_empty() && missing_files.len() >= row.files.len() {
                reasons.push("all_files_missing");
            }
            if prune_stale && !stale_files.is_empty() {
                reasons.push("stale_files");
            }
            if let Some(min_age) = min_age_secs
                && row.access_count == 0
                && now.saturating_sub(row.updated_at) >= min_age
                && row.importance < 0.85
            {
                reasons.push("unused_old");
            }
            if !reasons.is_empty() {
                let entry = candidates
                    .entry(row.id)
                    .or_insert_with(|| (row.kind.clone(), row.title.clone(), Vec::new()));
                for r in reasons {
                    if !entry.2.contains(&r) {
                        entry.2.push(r);
                    }
                }
            }
        }
    }

    let items: Vec<Value> = candidates
        .iter()
        .map(|(id, (kind, title, reasons))| {
            json!({
                "id": id,
                "kind": kind,
                "title": title,
                "reasons": reasons,
            })
        })
        .collect();

    if !apply {
        return Ok(json!({
            "action": "prune",
            "dry_run": true,
            "scope": scope,
            "count": items.len(),
            "candidates": items,
        }));
    }

    let tx = conn.transaction()?;
    for &id in candidates.keys() {
        let _ = tx.execute(
            "UPDATE experience_signals SET promoted_memory_id = NULL WHERE promoted_memory_id = ?1",
            params![id],
        );
        tx.execute("DELETE FROM memories WHERE id = ?1", params![id])?;
        tx.execute("DELETE FROM memories_fts WHERE mem_id = ?1", params![id])?;
    }
    tx.commit()?;

    Ok(json!({
        "action": "prune",
        "dry_run": false,
        "scope": scope,
        "deleted_count": items.len(),
        "deleted": items,
    }))
}

fn action_export(
    conn: &Connection,
    root: Option<&Path>,
    scope: &str,
    input: MemoryInput,
) -> Result<Value> {
    let banks = resolve_read_banks(root, scope)?;
    let kind_filter = input.kind.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let tag_filter = input.tag.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let rows = load_bank_rows(conn, &banks)?;

    let mut grouped: BTreeMap<String, Vec<&StoredMemoryRow>> = BTreeMap::new();
    let mut count = 0usize;
    for row in &rows {
        if let Some(kf) = kind_filter
            && !row.kind.eq_ignore_ascii_case(kf)
        {
            continue;
        }
        if let Some(tf) = tag_filter
            && !row.tags.iter().any(|t| t.eq_ignore_ascii_case(tf))
        {
            continue;
        }
        grouped.entry(row.kind.clone()).or_default().push(row);
        count += 1;
    }

    let kind_order = [
        "pitfall",
        "convention",
        "architecture",
        "decision",
        "workflow",
        "fact",
    ];
    let mut md = format!("# OMP Memories ({scope}, {count} entries)\n");
    let mut emitted_kinds: HashSet<String> = HashSet::new();

    for kind_name in kind_order
        .iter()
        .copied()
        .chain(grouped.keys().map(String::as_str))
    {
        if !emitted_kinds.insert(kind_name.to_owned()) {
            continue;
        }
        let Some(entries) = grouped.get(kind_name) else {
            continue;
        };
        let _ = writeln!(md, "\n## {kind_name}");
        for row in entries {
            let root_buf = root
                .map(Path::to_path_buf)
                .or_else(|| row.root_path.as_deref().map(PathBuf::from));
            let (stale_files, missing_files) =
                check_file_staleness(root_buf.as_deref(), &row.hashes);
            let stale_badge = if !stale_files.is_empty() || !missing_files.is_empty() {
                " [stale]"
            } else {
                ""
            };
            let mut meta = vec![format!("importance: {:.2}", row.importance)];
            if !row.tags.is_empty() {
                meta.push(format!("tags: {}", row.tags.join(", ")));
            }
            if !row.files.is_empty() {
                meta.push(format!("files: {}", row.files.join(", ")));
            }
            let _ = writeln!(
                md,
                "- **#{} {}** ({}){}",
                row.id,
                row.title,
                meta.join(" | "),
                stale_badge
            );
            for line in row.content.lines() {
                let _ = writeln!(md, "  {line}");
            }
        }
    }

    Ok(json!({
        "action": "export",
        "scope": scope,
        "count": count,
        "markdown": md,
    }))
}

/// Fast read-only helper for `session-start` hook: prioritizes fresh memories over stale ones,
/// caps stale items to at most 1 slot, and returns total/stale counts for compact folding.
pub fn top_project_memories_summary(workspace_dir: &Path, limit: usize) -> ProjectMemorySummary {
    if limit == 0 {
        return ProjectMemorySummary::default();
    }
    let Ok(canonical) = crate::path_guard::canonicalize_clean(workspace_dir) else {
        return ProjectMemorySummary::default();
    };
    let Some(conn) = open_ro_existing() else {
        return ProjectMemorySummary::default();
    };
    let bank = project_bank(&canonical);
    let total_count: usize = conn
        .query_row(
            "SELECT COUNT(*) FROM memories WHERE bank = ?1",
            params![&bank],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0)
        .max(0) as usize;
    if total_count == 0 {
        return ProjectMemorySummary::default();
    }
    let scan_limit = (limit.saturating_mul(5)).clamp(24, 100) as i64;
    let Ok(mut stmt) = conn.prepare(
        "SELECT id, kind, title, content, file_hashes_json
         FROM memories
         WHERE bank = ?1
         ORDER BY importance DESC, updated_at DESC, id DESC
         LIMIT ?2",
    ) else {
        return ProjectMemorySummary::default();
    };
    let Ok(rows) = stmt.query_map(params![&bank, scan_limit], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
        ))
    }) else {
        return ProjectMemorySummary::default();
    };

    let mut fresh: Vec<MemoryBrief> = Vec::new();
    let mut stale_list: Vec<MemoryBrief> = Vec::new();
    for row in rows.flatten() {
        let (id, kind, title, content, hashes_json) = row;
        let hashes: BTreeMap<String, String> = serde_json::from_str(&hashes_json).unwrap_or_default();
        let (stale_files, missing_files) = check_file_staleness(Some(&canonical), &hashes);
        let stale = !stale_files.is_empty() || !missing_files.is_empty();
        let brief = MemoryBrief {
            id,
            kind,
            title,
            snippet: compact_snippet(&content, 100),
            stale,
        };
        if stale {
            stale_list.push(brief);
        } else {
            fresh.push(brief);
        }
    }

    let stale_count = stale_list.len();
    let mut items: Vec<MemoryBrief> = fresh.into_iter().take(limit).collect();
    if items.len() < limit
        && let Some(first_stale) = stale_list.into_iter().next()
    {
        items.push(first_stale);
    }

    ProjectMemorySummary {
        items,
        total_count,
        stale_count,
    }
}

/// Fast read-only helper for `session-start` hook to surface top architectural/pitfall notes.
pub fn top_project_memories(workspace_dir: &Path, limit: usize) -> Vec<MemoryBrief> {
    top_project_memories_summary(workspace_dir, limit).items
}

/// Ultra-fast read-only lookup for memories bound to specific relative file paths
/// (used by `batch_edit`, `smart_read`, and `repo_index(action="blast_radius")`).
/// Never creates `memory.sqlite` if absent.
pub fn memories_for_files(
    workspace_dir: &Path,
    rel_paths: &[String],
    kinds: &[&str],
    limit: usize,
) -> Vec<MemoryBrief> {
    if rel_paths.is_empty() || limit == 0 {
        return Vec::new();
    }
    let Ok(canonical) = crate::path_guard::canonicalize_clean(workspace_dir) else {
        return Vec::new();
    };
    let Some(conn) = open_ro_existing() else {
        return Vec::new();
    };
    let target_set: HashSet<String> = rel_paths
        .iter()
        .map(|p| normalize_rel_file(p))
        .filter(|p| !p.is_empty())
        .collect();
    if target_set.is_empty() {
        return Vec::new();
    }
    let bank = project_bank(&canonical);
    let Ok(mut stmt) = conn.prepare(
        "SELECT id, kind, title, content, files_json, file_hashes_json, importance, updated_at
         FROM memories
         WHERE bank = ?1 AND files_json != '[]'",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map(params![&bank], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, String>(5)?,
            r.get::<_, f64>(6)?,
            r.get::<_, i64>(7)?,
        ))
    }) else {
        return Vec::new();
    };

    let mut matched: Vec<(u8, u8, f64, i64, MemoryBrief)> = Vec::new();
    for row in rows.flatten() {
        let (id, kind, title, content, files_json, hashes_json, importance, updated_at) = row;
        if !kinds.is_empty() && !kinds.iter().any(|k| kind.eq_ignore_ascii_case(k)) {
            continue;
        }
        let files: Vec<String> = serde_json::from_str(&files_json).unwrap_or_default();
        if !files
            .iter()
            .any(|f| target_set.contains(&normalize_rel_file(f)))
        {
            continue;
        }
        let hashes: BTreeMap<String, String> = serde_json::from_str(&hashes_json).unwrap_or_default();
        let (stale_files, missing_files) = check_file_staleness(Some(&canonical), &hashes);
        let stale = !stale_files.is_empty() || !missing_files.is_empty();
        let kind_rank = match kind.as_str() {
            "pitfall" => 0,
            "convention" => 1,
            _ => 2,
        };
        matched.push((
            kind_rank,
            u8::from(stale),
            importance,
            updated_at,
            MemoryBrief {
                id,
                kind,
                title,
                snippet: compact_snippet(&content, 120),
                stale,
            },
        ));
    }

    matched.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal))
            .then_with(|| b.3.cmp(&a.3))
            .then_with(|| b.4.id.cmp(&a.4.id))
    });
    matched.into_iter().take(limit).map(|(_, _, _, _, b)| b).collect()
}

const PROMPT_STOPWORDS: &[&str] = &[
    "the", "and", "for", "with", "this", "that", "from", "what", "how", "can", "you", "are",
    "not", "but", "have", "will", "please", "help", "check", "look", "make", "need", "want",
    "一下", "什么", "怎么", "可以", "这个", "那个", "帮我", "看看", "现在", "能不能", "不是",
    "需要", "是否", "一下吧", "怎么弄", "继续", "好的", "可以吗",
];

/// Fast read-only prompt-aware recall for `PreInvocation` hook.
/// Never creates `memory.sqlite` if absent and enforces a relevance gate so casual chatter
/// produces an empty result (`{}`) without injecting noise.
pub fn recall_for_prompt(workspace_dir: &Path, query: &str, limit: usize) -> Vec<MemoryBrief> {
    let trimmed = query.trim();
    if trimmed.chars().count() < 2 || limit == 0 {
        return Vec::new();
    }
    let Ok(canonical) = crate::path_guard::canonicalize_clean(workspace_dir) else {
        return Vec::new();
    };
    let Some(conn) = open_ro_existing() else {
        return Vec::new();
    };

    let mut informative: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    for tok in expand_query_tokens(trimmed) {
        let lower = tok.to_ascii_lowercase();
        let char_len = lower.chars().count();
        if char_len < 2 || PROMPT_STOPWORDS.contains(&lower.as_str()) {
            continue;
        }
        if seen.insert(lower.clone()) {
            informative.push(lower);
        }
    }
    if informative.is_empty() {
        return Vec::new();
    }
    // Prefer longer / higher-signal tokens first (keeping CJK bigrams alongside ASCII words).
    informative.sort_by(|a, b| {
        let a_prio = if !a.is_ascii() && a.chars().count() == 2 {
            6
        } else {
            a.chars().count()
        };
        let b_prio = if !b.is_ascii() && b.chars().count() == 2 {
            6
        } else {
            b.chars().count()
        };
        b_prio.cmp(&a_prio).then_with(|| a.cmp(b))
    });
    informative.truncate(16);

    let fts_expr = informative
        .iter()
        .map(|t| format!("\"{}\"*", t.replace('"', "")))
        .collect::<Vec<_>>()
        .join(" OR ");
    if fts_expr.is_empty() {
        return Vec::new();
    }

    let banks = [project_bank(&canonical), "global".to_owned()];
    let Ok(mut stmt) = conn.prepare(
        "SELECT m.id, m.bank, m.title, m.content, m.kind, m.tags, m.file_hashes_json,
                m.importance, m.updated_at, memories_fts.split_tokens, bm25(memories_fts)
         FROM memories_fts
         JOIN memories m ON m.id = memories_fts.mem_id
         WHERE memories_fts MATCH ?1
         ORDER BY bm25(memories_fts)
         LIMIT 40",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map(params![&fts_expr], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, String>(5)?,
            r.get::<_, String>(6)?,
            r.get::<_, f64>(7)?,
            r.get::<_, i64>(8)?,
            r.get::<_, String>(9)?,
            r.get::<_, f64>(10).unwrap_or(0.0),
        ))
    }) else {
        return Vec::new();
    };

    let now = now_epoch_secs();
    let q_lower = trimmed.to_ascii_lowercase();
    let mut scored: Vec<(f64, i64, String, String, String, String)> = Vec::new();

    for row in rows.flatten() {
        let (
            id,
            bank,
            title,
            content,
            kind,
            tags_json,
            hashes_json,
            importance,
            updated_at,
            split_tokens,
            bm25,
        ) = row;
        if !banks.iter().any(|b| b == &bank) {
            continue;
        }
        let title_lower = title.to_ascii_lowercase();
        let tags_lower = tags_json.to_ascii_lowercase();
        let haystack = format!(
            "{title_lower} {} {tags_lower} {}",
            content.to_ascii_lowercase(),
            split_tokens.to_ascii_lowercase()
        );

        let mut matched_tokens = 0usize;
        let mut high_signal_title_hit = false;
        let mut high_signal_body_hit = false;
        for tok in &informative {
            if haystack.contains(tok.as_str()) {
                matched_tokens += 1;
                let non_ascii = !tok.is_ascii();
                let chars = tok.chars().count();
                let strong_tok = (non_ascii && chars >= 2) || chars >= 5;
                if strong_tok {
                    high_signal_body_hit = true;
                    if title_lower.contains(tok.as_str()) || tags_lower.contains(tok.as_str()) {
                        high_signal_title_hit = true;
                    }
                }
            }
        }

        let passes_gate = if informative.len() >= 2 {
            matched_tokens >= 2 || high_signal_title_hit
        } else {
            matched_tokens >= 1 && (high_signal_body_hit || informative[0].chars().count() >= 3)
        };
        if !passes_gate {
            continue;
        }

        let age_days = ((now - updated_at).max(0) as f64) / 86_400.0;
        let recency = 1.0 / (1.0 + age_days / 30.0);
        let bm25_pos = (-bm25).clamp(0.1, 30.0);
        let title_boost = if title_lower.contains(&q_lower) || high_signal_title_hit {
            1.5
        } else {
            1.0
        };
        let overlap_boost = 1.0 + (matched_tokens as f64 / informative.len() as f64) * 0.5;
        let score =
            bm25_pos * (0.5 + importance) * (0.6 + 0.4 * recency) * title_boost * overlap_boost;

        scored.push((score, id, kind, title, content, hashes_json));
    }

    scored.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.1.cmp(&a.1))
    });
    // Defer blake3 staleness hashing to top-N candidates only, applying a 0.7x
    // demotion to stale entries so fresh memories rank ahead of equally relevant stale ones.
    let top_n = limit.saturating_mul(3).max(6);
    let mut ranked: Vec<(f64, MemoryBrief)> = scored
        .into_iter()
        .take(top_n)
        .map(|(score, id, kind, title, content, hashes_json)| {
            let hashes: BTreeMap<String, String> =
                serde_json::from_str(&hashes_json).unwrap_or_default();
            let (stale_files, missing_files) = check_file_staleness(Some(&canonical), &hashes);
            let stale = !stale_files.is_empty() || !missing_files.is_empty();
            let adjusted = if stale { score * 0.7 } else { score };
            (
                adjusted,
                MemoryBrief {
                    id,
                    kind,
                    title,
                    snippet: compact_snippet(&content, 140),
                    stale,
                },
            )
        })
        .collect();
    ranked.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.1.id.cmp(&a.1.id))
    });
    ranked.into_iter().take(limit).map(|(_, brief)| brief).collect()
}

#[allow(clippy::too_many_arguments)]
fn format_memory_row(
    id: i64,
    bank: &str,
    active_root: Option<&Path>,
    stored_root: Option<&str>,
    title: &str,
    content: &str,
    kind: &str,
    tags: Vec<String>,
    files_json: &str,
    hashes_json: &str,
    importance: f64,
    updated_at: i64,
    access_count: i64,
    score: Option<f64>,
) -> Value {
    let files: Vec<String> = serde_json::from_str(files_json).unwrap_or_default();
    let hashes: BTreeMap<String, String> = serde_json::from_str(hashes_json).unwrap_or_default();
    let root_buf = active_root
        .map(Path::to_path_buf)
        .or_else(|| stored_root.map(PathBuf::from));
    let (stale_files, missing_files) = check_file_staleness(root_buf.as_deref(), &hashes);

    let mut obj = json!({
        "id": id,
        "bank": bank,
        "title": title,
        "kind": kind,
        "importance": importance,
        "tags": tags,
        "files": files,
        "content": content,
        "updated_at": updated_at,
        "access_count": access_count,
    });
    if let Some(s) = score {
        obj["score"] = json!(s);
    }
    if !stale_files.is_empty() {
        obj["stale_files"] = json!(stale_files);
    }
    if !missing_files.is_empty() {
        obj["missing_files"] = json!(missing_files);
    }
    obj
}

fn resolve_write_bank(root: Option<&Path>, scope: &str) -> Result<(String, Option<String>)> {
    match scope {
        "global" => Ok(("global".into(), None)),
        "project" | "project_and_global" => {
            let r = root.context("`root` is required when retaining project-scoped memory")?;
            Ok((project_bank(r), Some(r.to_string_lossy().into_owned())))
        }
        other => bail!("unsupported scope '{other}'; expected project, project_and_global, or global"),
    }
}

fn resolve_read_banks(root: Option<&Path>, scope: &str) -> Result<Vec<String>> {
    match scope {
        "global" => Ok(vec!["global".into()]),
        "project" => {
            let r = root.context("`root` is required for project-scoped memory lookup")?;
            Ok(vec![project_bank(r)])
        }
        "project_and_global" => {
            let mut banks = vec!["global".into()];
            if let Some(r) = root {
                banks.push(project_bank(r));
            }
            Ok(banks)
        }
        other => bail!("unsupported scope '{other}'; expected project, project_and_global, or global"),
    }
}

fn normalize_kind(raw: Option<&str>) -> Result<String> {
    let Some(k) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok("fact".into());
    };
    let lower = k.to_ascii_lowercase();
    ensure!(
        VALID_KINDS.contains(&lower.as_str()),
        "unsupported memory kind '{k}'; valid kinds: {}",
        VALID_KINDS.join(", ")
    );
    Ok(lower)
}

fn normalize_tags(tags: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for t in tags {
        let clean = t.trim().to_ascii_lowercase();
        if !clean.is_empty() && seen.insert(clean.clone()) {
            out.push(clean);
        }
    }
    out
}

fn capture_file_hashes(
    root: Option<&Path>,
    files: &[String],
) -> (Vec<String>, BTreeMap<String, String>) {
    let mut norm_files = Vec::new();
    let mut hashes = BTreeMap::new();
    let Some(root) = root else {
        return (files.to_vec(), hashes);
    };
    for raw in files {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(abs) = resolve_file_in_root(root, Path::new(trimmed)) {
            let rel = display_relative(root, &abs);
            if !norm_files.contains(&rel) {
                norm_files.push(rel.clone());
            }
            if let Ok(bytes) = fs::read(&abs) {
                hashes.insert(rel, short_blake3(&bytes));
            }
        } else {
            let clean = trimmed.replace('\\', "/");
            if !norm_files.contains(&clean) {
                norm_files.push(clean);
            }
        }
    }
    (norm_files, hashes)
}

fn check_file_staleness(
    root: Option<&Path>,
    stored_hashes: &BTreeMap<String, String>,
) -> (Vec<String>, Vec<String>) {
    let mut stale = Vec::new();
    let mut missing = Vec::new();
    let Some(root) = root else {
        return (stale, missing);
    };
    for (rel, expected_hash) in stored_hashes {
        let abs = root.join(rel);
        match fs::read(&abs) {
            Ok(bytes) => {
                if short_blake3(&bytes) != *expected_hash {
                    stale.push(rel.clone());
                }
            }
            Err(_) => missing.push(rel.clone()),
        }
    }
    (stale, missing)
}

fn build_searchable_tokens(title: &str, content: &str, tags: &[String], files: &[String]) -> String {
    let mut set = HashSet::new();
    let mut out = Vec::new();
    let combined = format!("{title} {content} {} {}", tags.join(" "), files.join(" "));
    for tok in split_identifier_tokens(&combined) {
        if set.insert(tok.clone()) {
            out.push(tok.clone());
        }
        for stem in english_stems(&tok) {
            if set.insert(stem.clone()) {
                out.push(stem);
            }
        }
    }
    for bg in extract_cjk_bigrams(&combined) {
        if set.insert(bg.clone()) {
            out.push(bg);
        }
    }
    out.join(" ")
}

fn expand_query_tokens(query: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for bg in extract_cjk_bigrams(query) {
        if seen.insert(bg.clone()) {
            out.push(bg);
        }
    }
    for tok in split_identifier_tokens(query) {
        if tok.is_empty() {
            continue;
        }
        if seen.insert(tok.clone()) {
            out.push(tok.clone());
        }
        for stem in english_stems(&tok) {
            if seen.insert(stem.clone()) {
                out.push(stem);
            }
        }
    }
    out.truncate(32);
    out
}

/// Emit overlapping 2-character bigrams directly from raw text for adjacent CJK characters
/// so natural Chinese/Japanese sentences without spaces match cleanly in SQLite FTS5.
fn extract_cjk_bigrams(text: &str) -> Vec<String> {
    if text.is_ascii() {
        return Vec::new();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    for win in chars.windows(2) {
        if is_cjk(win[0]) && is_cjk(win[1]) {
            let mut s = String::with_capacity(6);
            s.push(win[0]);
            s.push(win[1]);
            out.push(s);
            if out.len() >= 32 {
                break;
            }
        }
    }
    out
}

fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0x3040..=0x30FF | 0xAC00..=0xD7AF
    )
}

/// Lightweight `mnemopi`-inspired English morphological stem expansion for words >= 4 chars.
fn english_stems(word: &str) -> Vec<String> {
    if word.len() < 4 || !word.is_ascii() {
        return Vec::new();
    }
    let mut stems = Vec::new();
    for suffix in ["ments", "ment", "ions", "ion", "ing", "ies", "ied", "ers", "er", "es", "ed", "s", "d"] {
        if let Some(base) = word.strip_suffix(suffix)
            && base.len() >= 3
        {
            stems.push(base.to_owned());
            if matches!(suffix, "ing" | "ion" | "ions") {
                stems.push(format!("{base}e"));
            }
            if matches!(suffix, "ies" | "ied") {
                stems.push(format!("{base}y"));
            }
        }
    }
    stems
}

pub(crate) fn now_epoch_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

#[cfg(test)]
pub(crate) static MEMORY_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_retain_recall_scoping_staleness_edit_and_forget() -> Result<()> {
        let _guard = MEMORY_ENV_LOCK.lock().unwrap();
        let db_dir = tempfile::tempdir()?;
        let db_file = db_dir.path().join("mem.sqlite");
        let repo = tempfile::tempdir()?;
        let root = repo.path().canonicalize()?;
        fs::create_dir_all(root.join("src"))?;
        fs::write(root.join("src/cache.rs"), "pub fn init_cache() {}\n")?;
        unsafe {
            std::env::set_var("OMP_MEMORY_DB", &db_file);
        }

        // 1. Retain project architecture memory with attached file
        let retained = execute(MemoryInput {
            action: "retain".into(),
            root: Some(root.clone()),
            scope: Some("project".into()),
            title: Some("Redis Caching Flow".into()),
            content: Some("Uses ReadLedger and initCache for deduplication and 缓存策略.".into()),
            kind: Some("architecture".into()),
            tags: Some(vec!["cache".into(), "perf".into()]),
            files: Some(vec!["src/cache.rs".into()]),
            importance: Some(0.9),
            ..Default::default()
        })?;
        let id = retained["id"].as_i64().unwrap();
        assert_eq!(retained["files_tracked"], 1);

        // 2. Retain global memory
        execute(MemoryInput {
            action: "retain".into(),
            scope: Some("global".into()),
            title: Some("Git Rule".into()),
            content: Some("Never force push main branch.".into()),
            kind: Some("convention".into()),
            ..Default::default()
        })?;

        // 3. Recall via morphological stem + camelCase + Chinese query
        let recalled = execute(MemoryInput {
            action: "recall".into(),
            root: Some(root.clone()),
            scope: Some("project".into()),
            query: Some("init cache 缓存".into()),
            ..Default::default()
        })?;
        assert_eq!(recalled["count"], 1);
        assert_eq!(recalled["items"][0]["id"], id);
        assert!(recalled["items"][0].get("stale_files").is_none());

        // 4. Modify attached file -> stale_files flagged automatically!
        fs::write(root.join("src/cache.rs"), "pub fn init_cache_v2() {}\n")?;
        let recalled_stale = execute(MemoryInput {
            action: "recall".into(),
            root: Some(root.clone()),
            scope: Some("project".into()),
            query: Some("caching".into()),
            ..Default::default()
        })?;
        assert_eq!(recalled_stale["items"][0]["stale_files"][0], "src/cache.rs");

        // 5. top_project_memories surfaces stale brief for session-start
        let briefs = top_project_memories(&root, 4);
        assert_eq!(briefs.len(), 1);
        assert!(briefs[0].stale);

        // 6. Edit refreshes hash -> no longer stale
        execute(MemoryInput {
            action: "edit".into(),
            root: Some(root.clone()),
            id: Some(id),
            content: Some("Updated to init_cache_v2.".into()),
            ..Default::default()
        })?;
        let recalled_fresh = execute(MemoryInput {
            action: "recall".into(),
            root: Some(root.clone()),
            scope: Some("project_and_global".into()),
            query: Some("init_cache_v2".into()),
            ..Default::default()
        })?;
        assert!(recalled_fresh["items"][0].get("stale_files").is_none());

        // 7. Stats & Forget
        let stats = execute(MemoryInput {
            action: "stats".into(),
            root: Some(root.clone()),
            ..Default::default()
        })?;
        assert_eq!(stats["total_memories"], 2);
        assert_eq!(stats["project_memories"], 1);
        assert_eq!(stats["global_memories"], 1);

        let forgot = execute(MemoryInput {
            action: "forget".into(),
            id: Some(id),
            ..Default::default()
        })?;
        assert_eq!(forgot["deleted"], true);

        unsafe {
            std::env::remove_var("OMP_MEMORY_DB");
        }
        Ok(())
    }

    #[test]
    fn recall_for_prompt_filters_noise_and_ranks_relevant_memories() -> Result<()> {
        let _guard = MEMORY_ENV_LOCK.lock().unwrap();
        let db_dir = tempfile::tempdir()?;
        let db_file = db_dir.path().join("prompt_mem.sqlite");
        let repo = tempfile::tempdir()?;
        let root = repo.path().canonicalize()?;
        fs::create_dir_all(root.join("src"))?;
        fs::write(root.join("src/elevator.rs"), "pub fn detect_rotary_elevator() {}\n")?;
        unsafe {
            std::env::set_var("OMP_MEMORY_DB", &db_file);
        }

        // Before DB exists, recall_for_prompt must return empty and NOT create the DB file.
        assert!(recall_for_prompt(&root, "rotary elevator", 3).is_empty());
        assert!(!db_file.exists());

        execute(MemoryInput {
            action: "retain".into(),
            root: Some(root.clone()),
            scope: Some("project".into()),
            title: Some("旋转电梯识别约定".into()),
            content: Some("Rotary elevator landing doors require shaft alignment check.".into()),
            kind: Some("architecture".into()),
            tags: Some(vec!["elevator".into(), "cad".into()]),
            files: Some(vec!["src/elevator.rs".into()]),
            importance: Some(0.95),
            ..Default::default()
        })?;

        // Relevant Chinese + English prompts hit cleanly.
        let zh_hits = recall_for_prompt(&root, "帮我看看旋转电梯的对齐逻辑", 3);
        assert_eq!(zh_hits.len(), 1);
        assert_eq!(zh_hits[0].title, "旋转电梯识别约定");
        assert!(!zh_hits[0].stale);

        let en_hits = recall_for_prompt(&root, "Fix rotary elevator shaft alignment bug", 3);
        assert_eq!(en_hits.len(), 1);

        // Casual chatter / unrelated prompts return empty.
        assert!(recall_for_prompt(&root, "好的继续吧", 3).is_empty());
        assert!(recall_for_prompt(&root, "update readme typo please", 3).is_empty());

        // File modification marks recalled brief as stale.
        fs::write(root.join("src/elevator.rs"), "pub fn detect_rotary_elevator_v2() {}\n")?;
        let stale_hits = recall_for_prompt(&root, "rotary elevator", 3);
        assert_eq!(stale_hits.len(), 1);
        assert!(stale_hits[0].stale);

        unsafe {
            std::env::remove_var("OMP_MEMORY_DB");
        }
        Ok(())
    }

    #[test]
    fn memory_audit_prune_export_stale_demotion_and_file_lookup() -> Result<()> {
        let _guard = MEMORY_ENV_LOCK.lock().unwrap();
        let db_dir = tempfile::tempdir()?;
        let db_file = db_dir.path().join("maint_mem.sqlite");
        let repo = tempfile::tempdir()?;
        let root = repo.path().canonicalize()?;
        fs::create_dir_all(root.join("src"))?;
        fs::write(root.join("src/stale_a.rs"), "pub fn a() {}\n")?;
        fs::write(root.join("src/stale_b.rs"), "pub fn b() {}\n")?;
        fs::write(root.join("src/missing.rs"), "pub fn gone() {}\n")?;
        fs::write(root.join("src/fresh.rs"), "pub fn ok() {}\n")?;
        unsafe {
            std::env::set_var("OMP_MEMORY_DB", &db_file);
        }

        // Fast-path: memories_for_files never creates DB when absent.
        assert!(memories_for_files(&root, &["src/fresh.rs".into()], &["pitfall"], 2).is_empty());
        assert!(!db_file.exists());

        // Retain 2 stale-to-be notes, 1 missing-to-be note, 2 fresh notes (pitfall + convention on same file),
        // and 1 duplicate-title note.
        let s1 = execute(MemoryInput {
            action: "retain".into(),
            root: Some(root.clone()),
            title: Some("Old Release v1".into()),
            content: Some("Release summary one".into()),
            kind: Some("architecture".into()),
            files: Some(vec!["src/stale_a.rs".into()]),
            importance: Some(0.95),
            ..Default::default()
        })?;
        let _s2 = execute(MemoryInput {
            action: "retain".into(),
            root: Some(root.clone()),
            title: Some("Old Release v2".into()),
            content: Some("Release summary two".into()),
            kind: Some("architecture".into()),
            files: Some(vec!["src/stale_b.rs".into()]),
            importance: Some(0.95),
            ..Default::default()
        })?;
        let m1 = execute(MemoryInput {
            action: "retain".into(),
            root: Some(root.clone()),
            title: Some("Deleted Module Note".into()),
            content: Some("Tracks a file that will be removed".into()),
            kind: Some("fact".into()),
            files: Some(vec!["src/missing.rs".into()]),
            importance: Some(0.6),
            ..Default::default()
        })?;
        let _f_conv = execute(MemoryInput {
            action: "retain".into(),
            root: Some(root.clone()),
            title: Some("Fresh Convention".into()),
            content: Some("Always validate fresh inputs".into()),
            kind: Some("convention".into()),
            files: Some(vec!["src/fresh.rs".into()]),
            importance: Some(0.9),
            ..Default::default()
        })?;
        let _f_pit = execute(MemoryInput {
            action: "retain".into(),
            root: Some(root.clone()),
            title: Some("Fresh Pitfall".into()),
            content: Some("Never skip lock guard in fresh.rs".into()),
            kind: Some("pitfall".into()),
            files: Some(vec!["src/fresh.rs".into()]),
            importance: Some(0.75),
            ..Default::default()
        })?;
        let _dup = execute(MemoryInput {
            action: "retain".into(),
            root: Some(root.clone()),
            title: Some("Old Release v1 copy".into()),
            content: Some("Duplicate release note".into()),
            kind: Some("architecture".into()),
            files: Some(vec!["src/stale_a.rs".into()]),
            importance: Some(0.5),
            ..Default::default()
        })?;

        // Mutate stale files & delete missing file.
        fs::write(root.join("src/stale_a.rs"), "pub fn a() { let _ = 1; }\n")?;
        fs::write(root.join("src/stale_b.rs"), "pub fn b() { let _ = 2; }\n")?;
        fs::remove_file(root.join("src/missing.rs"))?;

        // top_project_memories_summary prioritizes fresh over stale and caps stale to at most 1 slot.
        let summary = top_project_memories_summary(&root, 4);
        assert_eq!(summary.total_count, 6);
        assert_eq!(summary.stale_count, 4);
        assert_eq!(summary.items.len(), 3, "2 fresh + at most 1 stale slot");
        assert!(!summary.items[0].stale);
        assert!(!summary.items[1].stale);
        assert!(summary.items[2].stale);

        // memories_for_files ranks pitfall ahead of convention regardless of importance.
        let file_hits = memories_for_files(&root, &["./src/fresh.rs".into()], &["pitfall", "convention"], 2);
        assert_eq!(file_hits.len(), 2);
        assert_eq!(file_hits[0].kind, "pitfall");
        assert_eq!(file_hits[1].kind, "convention");

        // audit reports stale, missing, and duplicates.
        let audit = execute(MemoryInput {
            action: "audit".into(),
            root: Some(root.clone()),
            ..Default::default()
        })?;
        assert_eq!(audit["summary"]["total"], 6);
        assert_eq!(audit["summary"]["fresh"], 2);
        assert_eq!(audit["summary"]["stale"], 3);
        assert_eq!(audit["summary"]["missing"], 1);
        assert!(audit["summary"]["duplicate_pairs"].as_u64().unwrap() >= 1);

        // export emits grouped markdown.
        let exported = execute(MemoryInput {
            action: "export".into(),
            root: Some(root.clone()),
            ..Default::default()
        })?;
        let md = exported["markdown"].as_str().unwrap();
        assert!(md.contains("## pitfall"), "{md}");
        assert!(md.contains("Fresh Pitfall"), "{md}");
        assert!(md.contains("[stale]"), "{md}");

        // prune dry-run previews without deleting.
        let missing_id = m1["id"].as_i64().unwrap();
        let stale_id = s1["id"].as_i64().unwrap();
        let dry = execute(MemoryInput {
            action: "prune".into(),
            root: Some(root.clone()),
            ids: Some(vec![stale_id]),
            prune_missing: Some(true),
            apply: Some(false),
            ..Default::default()
        })?;
        assert_eq!(dry["dry_run"], true);
        assert_eq!(dry["count"], 2);

        // prune apply deletes both memories and FTS entries.
        let applied = execute(MemoryInput {
            action: "prune".into(),
            root: Some(root.clone()),
            ids: Some(vec![stale_id]),
            prune_missing: Some(true),
            apply: Some(true),
            ..Default::default()
        })?;
        assert_eq!(applied["dry_run"], false);
        assert_eq!(applied["deleted_count"], 2);

        let after_stats = execute(MemoryInput {
            action: "stats".into(),
            root: Some(root.clone()),
            ..Default::default()
        })?;
        assert_eq!(after_stats["project_memories"], 4);
        // Verify deleted missing note is gone from FTS recall too.
        let gone_recall = execute(MemoryInput {
            action: "recall".into(),
            root: Some(root.clone()),
            query: Some("Deleted Module Note".into()),
            ..Default::default()
        })?;
        assert!(
            gone_recall["items"]
                .as_array()
                .unwrap()
                .iter()
                .all(|i| i["id"].as_i64() != Some(missing_id))
        );

        unsafe {
            std::env::remove_var("OMP_MEMORY_DB");
        }
        Ok(())
    }
}
