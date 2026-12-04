//! Cross-session project & global knowledge memory (`memory`), inspired by `mnemopi`.
//!
//! Pure-Rust SQLite + FTS5 storage (zero ONNX/Node/GPU dependencies) with:
//! - Project-isolated (`project:<hash>`) and global (`global`) banks
//! - Identifier splitting (`camelCase`, `snake_case`), English morphological stemming, and CJK tokenization
//! - Hybrid BM25 × importance × recency recall
//! - Automatic `blake3` staleness verification on attached source files (`stale_files` / `missing_files`)

use std::{
    collections::{BTreeMap, HashSet},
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
    /// Action: `retain`, `recall`, `list`, `edit`, `forget`, or `stats`.
    pub action: String,
    /// Absolute project root directory (used for project bank scoping and file staleness hashing).
    #[serde(default)]
    pub root: Option<PathBuf>,
    /// Scope: `"project"` (default), `"project_and_global"`, or `"global"`.
    #[serde(default)]
    pub scope: Option<String>,
    /// Memory ID (required for `edit` and `forget`).
    #[serde(default)]
    pub id: Option<i64>,
    /// Short unique title within the bank (required for `retain`; upserts in place when matching).
    #[serde(default)]
    pub title: Option<String>,
    /// Concise factual knowledge note to persist (`retain` / `edit`).
    #[serde(default)]
    pub content: Option<String>,
    /// Category: `architecture`, `convention`, `pitfall`, `decision`, `workflow`, or `fact` (default).
    #[serde(default)]
    pub kind: Option<String>,
    /// Optional tags (e.g. `["auth", "db"]`).
    #[serde(default)]
    pub tags: Option<Vec<String>>,
    /// Optional single tag filter for `list` / `recall`.
    #[serde(default)]
    pub tag: Option<String>,
    /// Associated project-relative file paths; their `blake3` hashes are captured so `recall` flags `stale_files` when code changes.
    #[serde(default)]
    pub files: Option<Vec<String>>,
    /// Priority weight in `0.0..=1.0` (default: `0.7`).
    #[serde(default)]
    pub importance: Option<f64>,
    /// Natural language or code query for `recall`.
    #[serde(default)]
    pub query: Option<String>,
    /// Maximum notes to return (`recall` / `list`, default: 8).
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct MemoryBrief {
    pub id: i64,
    pub kind: String,
    pub title: String,
    pub snippet: String,
    pub stale: bool,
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

fn open_rw() -> Result<(Connection, PathBuf)> {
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
         );",
    )?;
    Ok((conn, path))
}

fn open_ro_existing() -> Option<Connection> {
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
        other => bail!(
            "unsupported memory action '{other}'; expected one of: retain, recall, list, edit, forget, stats"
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
    let project_count: Option<i64> = root.map(|r| {
        let bank = project_bank(r);
        conn.query_row(
            "SELECT COUNT(*) FROM memories WHERE bank = ?1",
            params![&bank],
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
    Ok(json!({
        "action": "stats",
        "db_path": db_path,
        "total_memories": total,
        "project_memories": project_count,
        "global_memories": global_count,
        "by_kind": by_kind,
    }))
}

/// Fast read-only helper for `session-start` hook to surface top architectural/pitfall notes.
pub fn top_project_memories(workspace_dir: &Path, limit: usize) -> Vec<MemoryBrief> {
    let Ok(canonical) = workspace_dir.canonicalize() else {
        return Vec::new();
    };
    let Some(conn) = open_ro_existing() else {
        return Vec::new();
    };
    let bank = project_bank(&canonical);
    let Ok(mut stmt) = conn.prepare(
        "SELECT id, kind, title, content, file_hashes_json
         FROM memories
         WHERE bank = ?1
         ORDER BY importance DESC, updated_at DESC
         LIMIT ?2",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map(params![&bank, limit as i64], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
        ))
    }) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for row in rows.flatten() {
        let (id, kind, title, content, hashes_json) = row;
        let hashes: BTreeMap<String, String> = serde_json::from_str(&hashes_json).unwrap_or_default();
        let (stale_files, missing_files) = check_file_staleness(Some(&canonical), &hashes);
        let stale = !stale_files.is_empty() || !missing_files.is_empty();
        let first_line = content.lines().next().unwrap_or("").trim();
        let snippet = if first_line.len() <= 100 {
            first_line.to_owned()
        } else {
            let cut = first_line.floor_char_boundary(97);
            format!("{}...", &first_line[..cut])
        };
        out.push(MemoryBrief {
            id,
            kind,
            title,
            snippet,
            stale,
        });
    }
    out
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
    let Ok(canonical) = workspace_dir.canonicalize() else {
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
    let mut scored: Vec<(f64, i64, MemoryBrief)> = Vec::new();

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

        let hashes: BTreeMap<String, String> =
            serde_json::from_str(&hashes_json).unwrap_or_default();
        let (stale_files, missing_files) = check_file_staleness(Some(&canonical), &hashes);
        let stale = !stale_files.is_empty() || !missing_files.is_empty();
        let first_line = content.lines().next().unwrap_or("").trim();
        let snippet = if first_line.len() <= 140 {
            first_line.to_owned()
        } else {
            let cut = first_line.floor_char_boundary(137);
            format!("{}...", &first_line[..cut])
        };

        scored.push((
            score,
            id,
            MemoryBrief {
                id,
                kind,
                title,
                snippet,
                stale,
            },
        ));
    }

    scored.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.1.cmp(&a.1))
    });
    scored.into_iter().take(limit).map(|(_, _, b)| b).collect()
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

fn now_epoch_secs() -> i64 {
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
}
