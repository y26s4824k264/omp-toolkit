//! SQLite + FTS5 persistent cache for `repo_index`.
//!
//! Stored outside the target workspace under `<cache_dir>/omp-toolkit/indexes/`
//! (or `OMP_INDEX_DIR` when overridden) so repositories are never dirtied.

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags, params};

pub const SCHEMA_VERSION: &str = "2";

#[derive(Debug, Clone)]
pub struct StoredFileMeta {
    pub id: i64,
    pub mtime_sec: i64,
    pub mtime_nsec: i64,
    pub byte_len: i64,
    pub blake3: String,
}

#[derive(Debug, Clone)]
pub struct ExtractedSymbol {
    pub name: String,
    pub parent_name: Option<String>,
    pub kind: String,
    pub signature: String,
    pub start_line: u32,
    pub end_line: u32,
    pub exported: bool,
}

#[derive(Debug, Clone)]
pub struct ExtractedChunk {
    pub symbol_name: Option<String>,
    pub parent_name: Option<String>,
    pub kind: String,
    pub signature: String,
    pub start_line: u32,
    pub end_line: u32,
    pub exported: bool,
    pub preview: String,
    pub doc_sig_raw: String,
    pub body_raw: String,
}

#[derive(Debug, Clone)]
pub struct ExtractedFile {
    pub rel_path: String,
    pub lang: String,
    pub mtime_sec: i64,
    pub mtime_nsec: i64,
    pub byte_len: i64,
    pub blake3: String,
    pub line_count: u32,
    pub imports: Vec<String>,
    pub tokens: Vec<String>,
    pub symbols: Vec<ExtractedSymbol>,
    pub chunks: Vec<ExtractedChunk>,
}

/// Resolve the cache directory for `repo_index` SQLite files.
pub fn indexes_dir() -> Result<PathBuf> {
    if let Ok(custom) = std::env::var("OMP_INDEX_DIR") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }
    if let Ok(custom) = std::env::var("OMP_TOOLKIT_CACHE_DIR") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed).join("indexes"));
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

    Ok(base.join("omp-toolkit").join("indexes"))
}

/// Deterministic SQLite path for a canonical workspace root.
pub fn index_db_path(canonical_root: &Path) -> Result<PathBuf> {
    let dir = indexes_dir()?;
    let key = blake3::hash(canonical_root.to_string_lossy().as_bytes()).to_hex();
    Ok(dir.join(format!("{}.sqlite", &key.as_str()[..16])))
}

/// Open (and initialize if needed) the read-write index DB for `canonical_root`.
pub fn open_rw(canonical_root: &Path) -> Result<(Connection, PathBuf)> {
    let path = index_db_path(canonical_root)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create index cache directory {}", parent.display()))?;
    }
    let conn = Connection::open(&path)
        .with_context(|| format!("open repo index DB {}", path.display()))?;
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;
         PRAGMA temp_store = MEMORY;",
    )?;
    ensure_schema(&conn, canonical_root)?;
    Ok((conn, path))
}

/// Open an existing index DB strictly read-only (returns `Ok(None)` if not built yet).
pub fn open_ro_existing(canonical_root: &Path) -> Result<Option<Connection>> {
    let path = index_db_path(canonical_root)?;
    if !path.is_file() {
        return Ok(None);
    }
    let conn = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(Duration::from_millis(200))?;
    Ok(Some(conn))
}

fn ensure_schema(conn: &Connection, canonical_root: &Path) -> Result<()> {
    let existing_ver: Option<String> = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'schema_version'",
            [],
            |r| r.get(0),
        )
        .ok();
    if existing_ver.as_deref() != Some(SCHEMA_VERSION) {
        conn.execute_batch(
            "DROP TABLE IF EXISTS chunks_search;
             DROP TABLE IF EXISTS chunks;
             DROP TABLE IF EXISTS symbols_search;
             DROP TABLE IF EXISTS symbols;
             DROP TABLE IF EXISTS files;
             DROP TABLE IF EXISTS meta;

             CREATE TABLE meta (
                 key TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             );

             CREATE TABLE files (
                 id INTEGER PRIMARY KEY,
                 rel_path TEXT UNIQUE NOT NULL,
                 lang TEXT NOT NULL,
                 mtime_sec INTEGER NOT NULL,
                 mtime_nsec INTEGER NOT NULL,
                 byte_len INTEGER NOT NULL,
                 blake3 TEXT NOT NULL,
                 line_count INTEGER NOT NULL,
                 imports_json TEXT NOT NULL,
                 token_set TEXT NOT NULL
             );

             CREATE TABLE symbols (
                 id INTEGER PRIMARY KEY,
                 file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
                 name TEXT NOT NULL,
                 parent_name TEXT,
                 kind TEXT NOT NULL,
                 signature TEXT NOT NULL,
                 start_line INTEGER NOT NULL,
                 end_line INTEGER NOT NULL,
                 exported INTEGER NOT NULL
             );

             CREATE TABLE chunks (
                 id INTEGER PRIMARY KEY,
                 file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
                 symbol_name TEXT,
                 parent_name TEXT,
                 kind TEXT NOT NULL,
                 signature TEXT NOT NULL,
                 start_line INTEGER NOT NULL,
                 end_line INTEGER NOT NULL,
                 exported INTEGER NOT NULL,
                 preview TEXT NOT NULL
             );

             CREATE INDEX idx_files_lang ON files(lang);
             CREATE INDEX idx_symbols_file ON symbols(file_id);
             CREATE INDEX idx_symbols_name ON symbols(name);
             CREATE INDEX idx_symbols_kind ON symbols(kind);
             CREATE INDEX idx_chunks_file ON chunks(file_id);

             CREATE VIRTUAL TABLE symbols_search USING fts5(
                 symbol_id UNINDEXED,
                 file_id UNINDEXED,
                 rel_path,
                 name,
                 split_tokens,
                 signature,
                 kind,
                 tokenize = 'unicode61 remove_diacritics 2'
             );

             CREATE VIRTUAL TABLE chunks_search USING fts5(
                 chunk_id UNINDEXED,
                 file_id UNINDEXED,
                 rel_path,
                 symbol_terms,
                 doc_sig_terms,
                 body_terms,
                 tokenize = 'unicode61 remove_diacritics 2'
             );",
        )?;
        conn.execute(
            "INSERT OR REPLACE INTO meta(key, value) VALUES ('schema_version', ?1)",
            params![SCHEMA_VERSION],
        )?;
    }
    conn.execute(
        "INSERT OR REPLACE INTO meta(key, value) VALUES ('root_path', ?1)",
        params![canonical_root.to_string_lossy().as_ref()],
    )?;
    Ok(())
}

/// Load existing `rel_path -> StoredFileMeta` map in one pass.
pub fn load_existing_files(conn: &Connection) -> Result<HashMap<String, StoredFileMeta>> {
    let mut stmt = conn.prepare(
        "SELECT id, rel_path, mtime_sec, mtime_nsec, byte_len, blake3 FROM files",
    )?;
    let mut map = HashMap::new();
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(1)?,
            StoredFileMeta {
                id: row.get(0)?,
                mtime_sec: row.get(2)?,
                mtime_nsec: row.get(3)?,
                byte_len: row.get(4)?,
                blake3: row.get(5)?,
            },
        ))
    })?;
    for row in rows {
        let (path, meta) = row?;
        map.insert(path, meta);
    }
    Ok(map)
}

/// Commit incremental sync updates (mtime-only touches, full upserts, and deletions) atomically.
pub fn apply_sync_changes(
    conn: &mut Connection,
    mtime_touches: &[(i64, i64, i64, i64)],
    upserts: &[ExtractedFile],
    removed_ids: &[i64],
) -> Result<()> {
    let tx = conn.transaction()?;

    if !removed_ids.is_empty() {
        let mut del_fts = tx.prepare("DELETE FROM symbols_search WHERE file_id = ?1")?;
        let mut del_chunk_fts = tx.prepare("DELETE FROM chunks_search WHERE file_id = ?1")?;
        let mut del_file = tx.prepare("DELETE FROM files WHERE id = ?1")?;
        for &id in removed_ids {
            del_fts.execute(params![id])?;
            del_chunk_fts.execute(params![id])?;
            del_file.execute(params![id])?;
        }
    }

    if !mtime_touches.is_empty() {
        let mut touch_stmt = tx.prepare(
            "UPDATE files SET mtime_sec = ?1, mtime_nsec = ?2, byte_len = ?3 WHERE id = ?4",
        )?;
        for &(id, sec, nsec, len) in mtime_touches {
            touch_stmt.execute(params![sec, nsec, len, id])?;
        }
    }

    if !upserts.is_empty() {
        let mut find_id = tx.prepare("SELECT id FROM files WHERE rel_path = ?1")?;
        let mut del_old_fts = tx.prepare("DELETE FROM symbols_search WHERE file_id = ?1")?;
        let mut del_old_chunk_fts = tx.prepare("DELETE FROM chunks_search WHERE file_id = ?1")?;
        let mut del_old_syms = tx.prepare("DELETE FROM symbols WHERE file_id = ?1")?;
        let mut del_old_chunks = tx.prepare("DELETE FROM chunks WHERE file_id = ?1")?;
        let mut ins_file = tx.prepare(
            "INSERT INTO files (rel_path, lang, mtime_sec, mtime_nsec, byte_len, blake3, line_count, imports_json, token_set)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )?;
        let mut upd_file = tx.prepare(
            "UPDATE files
             SET lang = ?1, mtime_sec = ?2, mtime_nsec = ?3, byte_len = ?4, blake3 = ?5,
                 line_count = ?6, imports_json = ?7, token_set = ?8
             WHERE id = ?9",
        )?;
        let mut ins_sym = tx.prepare(
            "INSERT INTO symbols (file_id, name, parent_name, kind, signature, start_line, end_line, exported)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )?;
        let mut ins_fts = tx.prepare(
            "INSERT INTO symbols_search (symbol_id, file_id, rel_path, name, split_tokens, signature, kind)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?;
        let mut ins_chunk = tx.prepare(
            "INSERT INTO chunks (file_id, symbol_name, parent_name, kind, signature, start_line, end_line, exported, preview)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )?;
        let mut ins_chunk_fts = tx.prepare(
            "INSERT INTO chunks_search (chunk_id, file_id, rel_path, symbol_terms, doc_sig_terms, body_terms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )?;

        for file in upserts {
            let imports_json = serde_json::to_string(&file.imports).unwrap_or_else(|_| "[]".into());
            let token_set = file.tokens.join(" ");

            let existing_id: Option<i64> = find_id
                .query_row(params![&file.rel_path], |r| r.get(0))
                .ok();
            let file_id = if let Some(id) = existing_id {
                del_old_fts.execute(params![id])?;
                del_old_chunk_fts.execute(params![id])?;
                del_old_syms.execute(params![id])?;
                del_old_chunks.execute(params![id])?;
                upd_file.execute(params![
                    &file.lang,
                    file.mtime_sec,
                    file.mtime_nsec,
                    file.byte_len,
                    &file.blake3,
                    file.line_count as i64,
                    &imports_json,
                    &token_set,
                    id,
                ])?;
                id
            } else {
                ins_file.execute(params![
                    &file.rel_path,
                    &file.lang,
                    file.mtime_sec,
                    file.mtime_nsec,
                    file.byte_len,
                    &file.blake3,
                    file.line_count as i64,
                    &imports_json,
                    &token_set,
                ])?;
                tx.last_insert_rowid()
            };

            for sym in &file.symbols {
                ins_sym.execute(params![
                    file_id,
                    &sym.name,
                    sym.parent_name.as_deref(),
                    &sym.kind,
                    &sym.signature,
                    sym.start_line as i64,
                    sym.end_line as i64,
                    i64::from(sym.exported),
                ])?;
                let sym_id = tx.last_insert_rowid();
                let split_tokens = build_symbol_split_tokens(
                    &sym.name,
                    sym.parent_name.as_deref(),
                    &file.rel_path,
                );
                ins_fts.execute(params![
                    sym_id,
                    file_id,
                    &file.rel_path,
                    &sym.name,
                    &split_tokens,
                    &sym.signature,
                    &sym.kind,
                ])?;
            }

            let rel_path_fts = build_fts_enriched_text(&file.rel_path, 512, 64);
            for chunk in &file.chunks {
                ins_chunk.execute(params![
                    file_id,
                    chunk.symbol_name.as_deref(),
                    chunk.parent_name.as_deref(),
                    &chunk.kind,
                    &chunk.signature,
                    chunk.start_line as i64,
                    chunk.end_line as i64,
                    i64::from(chunk.exported),
                    &chunk.preview,
                ])?;
                let chunk_id = tx.last_insert_rowid();
                let symbol_terms = build_chunk_symbol_terms(
                    chunk.symbol_name.as_deref(),
                    chunk.parent_name.as_deref(),
                    &chunk.kind,
                );
                let doc_sig_terms = build_fts_enriched_text(&chunk.doc_sig_raw, 2_048, 128);
                let body_terms = build_fts_enriched_text(&chunk.body_raw, 8_192, 256);
                ins_chunk_fts.execute(params![
                    chunk_id,
                    file_id,
                    &rel_path_fts,
                    &symbol_terms,
                    &doc_sig_terms,
                    &body_terms,
                ])?;
            }
        }
    }

    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    tx.execute(
        "INSERT OR REPLACE INTO meta(key, value) VALUES ('last_sync_ms', ?1)",
        params![now_ms.to_string()],
    )?;
    tx.commit()?;
    Ok(())
}

/// Split `camelCase`, `PascalCase`, `snake_case`, and path segments into lowercase searchable tokens.
pub fn split_identifier_tokens(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let chars: Vec<char> = input.chars().collect();
    for (idx, &ch) in chars.iter().enumerate() {
        if !ch.is_alphanumeric() {
            if !current.is_empty() {
                out.push(current.to_lowercase());
                current.clear();
            }
            continue;
        }
        if is_cjk(ch) {
            if !current.is_empty() {
                out.push(current.to_lowercase());
                current.clear();
            }
            out.push(ch.to_string());
            continue;
        }
        let prev_lower = idx > 0 && chars[idx - 1].is_lowercase();
        let next_lower = idx + 1 < chars.len() && chars[idx + 1].is_lowercase();
        let prev_upper = idx > 0 && chars[idx - 1].is_uppercase();
        if ch.is_uppercase() && !current.is_empty() && (prev_lower || (prev_upper && next_lower)) {
            out.push(current.to_lowercase());
            current.clear();
        }
        current.push(ch);
    }
    if !current.is_empty() {
        out.push(current.to_lowercase());
    }
    out
}

fn build_symbol_split_tokens(name: &str, parent: Option<&str>, rel_path: &str) -> String {
    let mut parts = split_identifier_tokens(name);
    parts.extend(extract_cjk_bigrams(name, 24));
    if let Some(p) = parent {
        parts.extend(split_identifier_tokens(p));
        parts.extend(extract_cjk_bigrams(p, 24));
    }
    parts.extend(split_identifier_tokens(rel_path));
    parts.extend(extract_cjk_bigrams(rel_path, 24));
    parts.sort();
    parts.dedup();
    parts.join(" ")
}

fn build_chunk_symbol_terms(
    symbol_name: Option<&str>,
    parent_name: Option<&str>,
    kind: &str,
) -> String {
    let mut parts = Vec::new();
    if let Some(name) = symbol_name {
        parts.push(name.to_owned());
        parts.extend(split_identifier_tokens(name));
        parts.extend(extract_cjk_bigrams(name, 24));
    }
    if let Some(parent) = parent_name {
        parts.push(parent.to_owned());
        parts.extend(split_identifier_tokens(parent));
        parts.extend(extract_cjk_bigrams(parent, 24));
    }
    if !kind.is_empty() {
        parts.push(kind.to_owned());
    }
    let mut seen = HashSet::with_capacity(parts.len());
    let mut deduped = Vec::with_capacity(parts.len());
    for part in parts {
        let key = part.to_ascii_lowercase();
        if !key.is_empty() && seen.insert(key) {
            deduped.push(part);
        }
    }
    deduped.join(" ")
}

/// Emit overlapping 2-character bigrams for contiguous CJK runs (and single-char fallback for
/// isolated 1-char CJK tokens) so unspaced Chinese/Japanese/Korean text matches cleanly in FTS5.
pub fn extract_cjk_bigrams(text: &str, max_bigrams: usize) -> Vec<String> {
    if text.is_ascii() || max_bigrams == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut run: Vec<char> = Vec::new();
    let flush = |run: &mut Vec<char>, out: &mut Vec<String>| {
        if run.is_empty() || out.len() >= max_bigrams {
            run.clear();
            return;
        }
        if run.len() == 1 {
            out.push(run[0].to_string());
        } else {
            for win in run.windows(2) {
                if out.len() >= max_bigrams {
                    break;
                }
                let mut bg = String::with_capacity(6);
                bg.push(win[0]);
                bg.push(win[1]);
                out.push(bg);
            }
        }
        run.clear();
    };
    for ch in text.chars() {
        if is_cjk(ch) {
            run.push(ch);
        } else if !run.is_empty() {
            flush(&mut run, &mut out);
            if out.len() >= max_bigrams {
                break;
            }
        }
    }
    flush(&mut run, &mut out);
    out
}

/// Enrich raw code/doc text for SQLite FTS5 `unicode61` indexing: preserves raw text term
/// frequencies and length normalization while appending `camelCase`/`PascalCase` split sub-tokens
/// and CJK 2-char overlapping bigrams.
pub fn build_fts_enriched_text(raw: &str, max_raw_bytes: usize, max_bigrams: usize) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let clipped = if trimmed.len() <= max_raw_bytes {
        trimmed
    } else {
        &trimmed[..trimmed.floor_char_boundary(max_raw_bytes)]
    };

    let mut extra: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    // Extract camelCase / PascalCase sub-tokens only for words that actually have case transitions
    // (snake_case is already tokenized by FTS5 unicode61 on `_`, though we also split compound tokens).
    for word in clipped.split(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
        if word.len() < 4 || word.len() > 64 {
            continue;
        }
        let has_lower = word.bytes().any(|b| b.is_ascii_lowercase());
        let has_upper = word.bytes().any(|b| b.is_ascii_uppercase());
        if has_lower && has_upper {
            for part in split_identifier_tokens(word) {
                if part.len() >= 2 && seen.insert(part.clone()) {
                    extra.push(part);
                    if extra.len() >= 256 {
                        break;
                    }
                }
            }
            if extra.len() >= 256 {
                break;
            }
        }
    }

    for bg in extract_cjk_bigrams(clipped, max_bigrams) {
        if seen.insert(bg.clone()) {
            extra.push(bg);
        }
    }

    if extra.is_empty() {
        clipped.to_owned()
    } else {
        let mut out = String::with_capacity(clipped.len() + 1 + extra.len() * 8);
        out.push_str(clipped);
        out.push('\n');
        out.push_str(&extra.join(" "));
        out
    }
}

pub fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0x3040..=0x30FF | 0xAC00..=0xD7AF
    )
}
