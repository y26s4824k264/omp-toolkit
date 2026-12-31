//! Zero-embedding incremental Tree-sitter repository index (`repo_index`).
//!
//! Eliminates cold-start embedding indexing pain on large/multi-branch repositories
//! by maintaining an incremental SQLite + FTS5 AST-chunk, symbol & import cache keyed on
//! `(mtime, size, blake3)` outside the workspace:
//! - `search`: unified multi-way RRF fusion (AST-chunk BM25F + symbols + zero-wait warm LSP)
//! - `map`: architectural Repo Map ranked by directed Def->Ref Personalized PageRank
//! - `symbols`: sub-millisecond cross-repo symbol lookup (exact/prefix/camelCase/CJK/FTS5)
//! - `rank`: AST-chunk BM25F file & passage window ranking (with CJK bigram support)
//! - `references`: fast static cross-file symbol usages without waiting for LSP
//! - `refresh` / `status` / `clear`: cache inspection and maintenance

pub mod blast;
pub mod db;
pub mod extract;
pub mod rank;

use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Result, bail};
use rmcp::schemars::{self, JsonSchema};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    lsp::{WarmLspSymbol, pool::LspPool},
    path_guard::{display_relative, resolve_in_root, resolve_root},
};

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RepoIndexInput {
    /// Absolute project root.
    pub root: PathBuf,
    /// `search`|`map`|`symbols`|`rank`|`references`|`blast_radius`|`refresh`|`status`|`clear`.
    pub action: String,
    /// Subdirectory/file prefix.
    #[serde(default)]
    pub path: Option<PathBuf>,
    /// Query, symbol (`references`), or base ref (`blast_radius`).
    #[serde(default)]
    pub query: Option<String>,
    /// Explicit keywords (`search`/`rank`).
    #[serde(default)]
    pub keywords: Option<Vec<String>>,
    /// Symbol kind filter.
    #[serde(default)]
    pub kind: Option<String>,
    /// Language filters (e.g. `["rust","ts"]`).
    #[serde(default)]
    pub languages: Option<Vec<String>>,
    /// Exported symbols only.
    #[serde(default)]
    pub exported_only: Option<bool>,
    /// Boosted/target files (`map`/`blast_radius`).
    #[serde(default)]
    pub focus_files: Option<Vec<String>>,
    /// Topic to boost in `map`.
    #[serde(default)]
    pub focus_query: Option<String>,
    /// Incremental sync first (default true).
    #[serde(default)]
    pub refresh: Option<bool>,
    /// Max hits.
    #[serde(default)]
    pub limit: Option<usize>,
    /// Inline byte budget (1000..=8200).
    #[serde(default)]
    pub max_bytes: Option<usize>,
}

/// Execute a `repo_index` action asynchronously, opportunistically fusing zero-wait warm LSP
/// `workspace/symbol` results (`<= 250ms`, never starting cold servers) for `action = "search"`.
pub async fn execute_async(input: RepoIndexInput, lsp_pool: Option<&Arc<LspPool>>) -> Result<Value> {
    let is_search = input.action.trim().eq_ignore_ascii_case("search");
    if is_search
        && let Some(pool) = lsp_pool
        && let Some(q) = input
            .query
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        let (warm_syms, warm_servers) = crate::lsp::query_warm_workspace_symbols(
            pool,
            &input.root,
            q,
            Duration::from_millis(250),
        )
        .await;
        return tokio::task::spawn_blocking(move || {
            execute_with_warm_lsp(input, &warm_syms, &warm_servers)
        })
        .await?;
    }
    tokio::task::spawn_blocking(move || execute(input)).await?
}

/// Execute a `repo_index` action synchronously (call via `spawn_blocking` from async MCP handlers).
pub fn execute(input: RepoIndexInput) -> Result<Value> {
    execute_with_warm_lsp(input, &[], &[])
}

/// Execute a `repo_index` action synchronously with pre-collected zero-wait warm LSP symbols.
pub fn execute_with_warm_lsp(
    input: RepoIndexInput,
    warm_lsp: &[WarmLspSymbol],
    warm_lsp_servers: &[String],
) -> Result<Value> {
    let root = resolve_root(&input.root)?;
    let action = input.action.trim().to_ascii_lowercase();

    let scope_prefix = match &input.path {
        Some(p) => {
            let resolved = resolve_in_root(&root, p)?;
            let rel = display_relative(&root, &resolved);
            if rel == "." || rel.is_empty() {
                None
            } else {
                Some(rel)
            }
        }
        None => None,
    };

    if action == "clear" {
        let db_path = db::index_db_path(&root)?;
        let existed = db_path.exists();
        if existed {
            let _ = fs::remove_file(&db_path);
            let _ = fs::remove_file(db_path.with_extension("sqlite-wal"));
            let _ = fs::remove_file(db_path.with_extension("sqlite-shm"));
        }
        return Ok(json!({
            "cleared": existed,
            "cache_path": db_path,
        }));
    }

    let (mut conn, db_path) = db::open_rw(&root)?;
    let should_refresh = match action.as_str() {
        "refresh" => true,
        "status" => input.refresh.unwrap_or(false),
        _ => input.refresh.unwrap_or(true),
    };

    let sync_stats = if should_refresh {
        Some(extract::sync_workspace(&mut conn, &root)?)
    } else {
        None
    };

    match action.as_str() {
        "refresh" => {
            let stats = sync_stats.expect("refresh always syncs");
            Ok(json!({
                "action": "refresh",
                "cache_path": db_path,
                "total_files": stats.total_files,
                "parsed_files": stats.parsed_files,
                "stat_skipped": stats.stat_skipped,
                "hash_skipped": stats.hash_skipped,
                "removed_files": stats.removed_files,
                "total_symbols": stats.total_symbols,
                "total_chunks": stats.total_chunks,
                "elapsed_ms": stats.elapsed_ms,
            }))
        }
        "status" => {
            let total_files: i64 = conn.query_row("SELECT COUNT(*) FROM files", [], |r| r.get(0))?;
            let total_symbols: i64 =
                conn.query_row("SELECT COUNT(*) FROM symbols", [], |r| r.get(0))?;
            let total_chunks: i64 =
                conn.query_row("SELECT COUNT(*) FROM chunks", [], |r| r.get(0))?;
            let last_sync_ms: Option<String> = conn
                .query_row(
                    "SELECT value FROM meta WHERE key = 'last_sync_ms'",
                    [],
                    |r| r.get(0),
                )
                .ok();
            let mut stmt = conn.prepare(
                "SELECT lang, COUNT(*) AS cnt FROM files GROUP BY lang ORDER BY cnt DESC LIMIT 20",
            )?;
            let mut languages = serde_json::Map::new();
            for row in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))? {
                let (lang, cnt) = row?;
                languages.insert(lang, json!(cnt));
            }
            Ok(json!({
                "action": "status",
                "root": root,
                "cache_path": db_path,
                "total_files": total_files,
                "total_symbols": total_symbols,
                "total_chunks": total_chunks,
                "last_sync_ms": last_sync_ms,
                "languages": languages,
            }))
        }
        "search" => {
            let limit = input.limit.unwrap_or(10).clamp(1, 40);
            let max_bytes = input.max_bytes.unwrap_or(7_500).clamp(1_000, 8_200);
            let mut res = rank::search_hybrid(
                &conn,
                &root,
                input.query.as_deref(),
                input.keywords.as_deref(),
                input.kind.as_deref(),
                input.exported_only.unwrap_or(false),
                scope_prefix.as_deref(),
                input.languages.as_deref(),
                warm_lsp,
                warm_lsp_servers,
                limit,
                max_bytes,
            )?;
            if let Some(stats) = sync_stats {
                res["sync_ms"] = json!(stats.elapsed_ms);
            }
            Ok(res)
        }
        "map" => {
            let max_files = input.limit.unwrap_or(80).clamp(5, 300);
            let max_bytes = input.max_bytes.unwrap_or(6_500).clamp(1_000, 8_200);
            let mut res = rank::build_repo_map(
                &conn,
                Some(&root),
                scope_prefix.as_deref(),
                input.languages.as_deref(),
                input.focus_files.as_deref(),
                input.focus_query.as_deref(),
                max_files,
                max_bytes,
            )?;
            if let Some(stats) = sync_stats {
                res["sync"] = json!({
                    "parsed_files": stats.parsed_files,
                    "stat_skipped": stats.stat_skipped,
                    "elapsed_ms": stats.elapsed_ms,
                });
            }
            Ok(res)
        }
        "symbols" => {
            let query = input.query.as_deref().unwrap_or("");
            let limit = input.limit.unwrap_or(20).clamp(1, 100);
            let max_bytes = input.max_bytes.unwrap_or(7_500).clamp(1_000, 8_200);
            let mut res = rank::search_symbols(
                &conn,
                query,
                input.kind.as_deref(),
                input.exported_only.unwrap_or(false),
                scope_prefix.as_deref(),
                input.languages.as_deref(),
                limit,
                max_bytes,
            )?;
            if let Some(stats) = sync_stats {
                res["sync_ms"] = json!(stats.elapsed_ms);
            }
            Ok(res)
        }
        "rank" => {
            let limit = input.limit.unwrap_or(6).clamp(1, 30);
            let max_bytes = input.max_bytes.unwrap_or(7_500).clamp(1_000, 8_200);
            let mut res = rank::rank_lexical_idf(
                &conn,
                &root,
                input.query.as_deref(),
                input.keywords.as_deref(),
                scope_prefix.as_deref(),
                input.languages.as_deref(),
                limit,
                max_bytes,
            )?;
            if let Some(stats) = sync_stats {
                res["sync_ms"] = json!(stats.elapsed_ms);
            }
            Ok(res)
        }
        "references" => {
            let sym = input.query.as_deref().unwrap_or("");
            let limit = input.limit.unwrap_or(25).clamp(1, 150);
            let max_bytes = input.max_bytes.unwrap_or(7_500).clamp(1_000, 8_200);
            let mut res = rank::find_references(
                &conn,
                &root,
                sym,
                scope_prefix.as_deref(),
                input.languages.as_deref(),
                limit,
                max_bytes,
            )?;
            if let Some(stats) = sync_stats {
                res["sync_ms"] = json!(stats.elapsed_ms);
            }
            Ok(res)
        }
        "blast_radius" => {
            let limit = input.limit.unwrap_or(15).clamp(1, 50);
            let max_bytes = input.max_bytes.unwrap_or(7_500).clamp(1_000, 8_200);
            let mut res = blast::analyze_blast_radius(
                &conn,
                &root,
                input.query.as_deref(),
                input.focus_files.as_deref(),
                scope_prefix.as_deref(),
                input.languages.as_deref(),
                limit,
                max_bytes,
            )?;
            if let Some(stats) = sync_stats {
                res["sync_ms"] = json!(stats.elapsed_ms);
            }
            Ok(res)
        }
        other => bail!(
            "unsupported repo_index action '{other}'; expected one of: search, map, symbols, rank, references, blast_radius, refresh, status, clear"
        ),
    }
}

/// Fast read-only cached index hint for `session-start` hook (never indexes on startup).
pub fn read_cached_map_hint(workspace_dir: &Path, max_bytes: usize) -> Option<String> {
    let canonical = crate::path_guard::canonicalize_clean(workspace_dir).ok()?;
    let conn = db::open_ro_existing(&canonical).ok()??;
    rank::read_cached_map_hint(&conn, max_bytes)
}

#[cfg(test)]
pub(super) static INDEX_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_index_map_symbols_rank_references_and_incremental_sync() -> Result<()> {
        let _guard = INDEX_ENV_LOCK.lock().unwrap();
        let cache_dir = tempfile::tempdir()?;
        let repo = tempfile::tempdir()?;
        let root = repo.path().canonicalize()?;
        unsafe {
            std::env::set_var("OMP_INDEX_DIR", cache_dir.path());
        }

        fs::create_dir_all(root.join("src"))?;
        fs::write(
            root.join("src/auth.rs"),
            "pub struct TokenVerifier {\n    pub secret: String,\n}\n\nimpl TokenVerifier {\n    pub fn verify_jwt_token(&self, token: &str) -> bool {\n        token.starts_with(&self.secret)\n    }\n}\n",
        )?;
        fs::write(
            root.join("src/handler.rs"),
            "use crate::auth::TokenVerifier;\n\npub fn handle_login(v: &TokenVerifier, tok: &str) -> bool {\n    v.verify_jwt_token(tok)\n}\n",
        )?;
        fs::write(
            root.join("src/App.vue"),
            "<script setup lang=\"ts\">\nexport function formatOrderTotal(amount: number) {\n  return `$${amount.toFixed(2)}`;\n}\n</script>\n<template><div>{{ formatOrderTotal(10) }}</div></template>\n",
        )?;

        // 1. Repo map + initial sync
        let map = execute(RepoIndexInput {
            root: root.clone(),
            action: "map".into(),
            path: None,
            query: None,
            keywords: None,
            kind: None,
            languages: None,
            exported_only: None,
            focus_files: None,
            focus_query: None,
            refresh: Some(true),
            limit: None,
            max_bytes: None,
        })?;
        assert_eq!(map["total_files"], 3);
        assert!(map["map"].as_str().unwrap().contains("TokenVerifier"));
        assert!(map["map"].as_str().unwrap().contains("formatOrderTotal"));

        // 2. Second refresh should be stat-skipped (0 parsed!)
        let refresh2 = execute(RepoIndexInput {
            root: root.clone(),
            action: "refresh".into(),
            path: None,
            query: None,
            keywords: None,
            kind: None,
            languages: None,
            exported_only: None,
            focus_files: None,
            focus_query: None,
            refresh: Some(true),
            limit: None,
            max_bytes: None,
        })?;
        assert_eq!(refresh2["parsed_files"], 0);
        assert_eq!(refresh2["stat_skipped"], 3);

        // 3. Cross-repo symbol search (camelCase & snake_case FTS5)
        let syms = execute(RepoIndexInput {
            root: root.clone(),
            action: "symbols".into(),
            path: None,
            query: Some("verify jwt".into()),
            keywords: None,
            kind: None,
            languages: None,
            exported_only: None,
            focus_files: None,
            focus_query: None,
            refresh: Some(false),
            limit: Some(10),
            max_bytes: None,
        })?;
        assert!(
            syms["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["name"] == "verify_jwt_token"),
            "unexpected symbols output: {syms}"
        );

        // 4. Lexical IDF rank
        let ranked = execute(RepoIndexInput {
            root: root.clone(),
            action: "rank".into(),
            path: None,
            query: Some("verify jwt token secret".into()),
            keywords: None,
            kind: None,
            languages: None,
            exported_only: None,
            focus_files: None,
            focus_query: None,
            refresh: Some(false),
            limit: Some(5),
            max_bytes: None,
        })?;
        assert_eq!(ranked["hits"][0]["file"], "src/auth.rs");
        assert!(
            ranked["hits"][0]["windows"][0]["snippet"]
                .as_str()
                .unwrap()
                .contains("verify_jwt_token")
        );

        // 5. Static references across files
        let refs = execute(RepoIndexInput {
            root: root.clone(),
            action: "references".into(),
            path: None,
            query: Some("TokenVerifier".into()),
            keywords: None,
            kind: None,
            languages: None,
            exported_only: None,
            focus_files: None,
            focus_query: None,
            refresh: Some(false),
            limit: Some(20),
            max_bytes: None,
        })?;
        assert!(
            refs["definitions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|d| d["kind"] == "struct" && d["file"] == "src/auth.rs"),
            "expected struct definition in src/auth.rs: {refs}"
        );
        assert!(
            refs["references"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["file"] == "src/handler.rs"),
            "expected reference in src/handler.rs: {refs}"
        );

        // 6. Cached map hint works read-only
        let hint = read_cached_map_hint(&root, 200).expect("cached map hint");
        assert!(hint.contains("3 files"), "{hint}");

        // 7. File deletion cleans up index
        fs::remove_file(root.join("src/App.vue"))?;
        let refresh3 = execute(RepoIndexInput {
            root: root.clone(),
            action: "refresh".into(),
            path: None,
            query: None,
            keywords: None,
            kind: None,
            languages: None,
            exported_only: None,
            focus_files: None,
            focus_query: None,
            refresh: Some(true),
            limit: None,
            max_bytes: None,
        })?;
        assert_eq!(refresh3["removed_files"], 1);
        assert_eq!(refresh3["total_files"], 2);

        unsafe {
            std::env::remove_var("OMP_INDEX_DIR");
        }
        Ok(())
    }

    #[test]
    fn repo_index_rank_respects_inline_byte_budget() -> Result<()> {
        let _guard = INDEX_ENV_LOCK.lock().unwrap();
        let cache_dir = tempfile::tempdir()?;
        let repo = tempfile::tempdir()?;
        let root = repo.path().canonicalize()?;
        unsafe {
            std::env::set_var("OMP_INDEX_DIR", cache_dir.path());
        }

        fs::create_dir_all(root.join("src"))?;
        for idx in 0..12 {
            let mut body = String::new();
            for block in 0..6 {
                body.push_str(&format!(
                    "pub fn ledger_delta_handler_{idx}_{block}(unchanged_token: &str) -> usize {{\n\
                     \x20   let delta_diff = unchanged_token.len() + {idx} + {block};\n\
                     \x20   let read_ledger_summary = format!(\"ReadLedger unchanged delta diff {{delta_diff}}\");\n\
                     \x20   read_ledger_summary.len()\n\
                     }}\n\n"
                ));
            }
            fs::write(root.join(format!("src/module_{idx:02}.rs")), body)?;
        }

        let ranked = execute(RepoIndexInput {
            root: root.clone(),
            action: "rank".into(),
            path: None,
            query: Some("ReadLedger unchanged delta diff".into()),
            keywords: None,
            kind: None,
            languages: None,
            exported_only: None,
            focus_files: None,
            focus_query: None,
            refresh: Some(true),
            limit: Some(12),
            max_bytes: Some(2_400),
        })?;

        let serialized_len = serde_json::to_string(&ranked)?.len();
        assert!(
            serialized_len <= 2_400,
            "compact JSON len {serialized_len} exceeded max_bytes 2400"
        );
        assert!(
            !ranked["hits"].as_array().unwrap().is_empty(),
            "expected at least 1 hit: {ranked}"
        );
        assert_eq!(ranked["total_hits"].as_u64(), Some(12));

        let budgeted = crate::output_budget::budget_json_response(&ranked, 2_400, "repo_index");
        assert!(
            !budgeted.contains("spill_path"),
            "budgeted response should not spill: {budgeted}"
        );
        let parsed: Value = serde_json::from_str(&budgeted)?;
        assert!(parsed["hits"].is_array(), "expected direct hits array: {parsed}");

        unsafe {
            std::env::remove_var("OMP_INDEX_DIR");
        }
        Ok(())
    }

    #[test]
    fn repo_index_cjk_bigrams_search_and_rank_hit_exact_ast_chunk() -> Result<()> {
        let _guard = INDEX_ENV_LOCK.lock().unwrap();
        let cache_dir = tempfile::tempdir()?;
        let repo = tempfile::tempdir()?;
        let root = repo.path().canonicalize()?;
        unsafe {
            std::env::set_var("OMP_INDEX_DIR", cache_dir.path());
        }

        fs::create_dir_all(root.join("internal/approval"))?;
        fs::create_dir_all(root.join("internal/misc"))?;
        fs::write(
            root.join("internal/approval/workflow.go"),
            "package approval\n\n\
             // 校验构件审批状态流转是否合法\n\
             func ValidateComponentApproval(fromStatus, toStatus string) error {\n\
             \tif fromStatus == toStatus {\n\
             \t\treturn nil\n\
             \t}\n\
             \t// 仅允许草稿到待审批流转\n\
             \treturn nil\n\
             }\n\n\
             // 清理历史日志\n\
             func PurgeAuditLogs() {}\n",
        )?;
        fs::write(
            root.join("internal/misc/noise.go"),
            "package misc\n\n// 用户登录会话刷新逻辑\nfunc RefreshUserSession(uid string) string {\n\treturn uid\n}\n",
        )?;

        let searched = execute(RepoIndexInput {
            root: root.clone(),
            action: "search".into(),
            path: None,
            query: Some("构件审批状态".into()),
            keywords: None,
            kind: None,
            languages: None,
            exported_only: None,
            focus_files: None,
            focus_query: None,
            refresh: Some(true),
            limit: Some(5),
            max_bytes: None,
        })?;
        assert_eq!(
            searched["hits"][0]["file"],
            "internal/approval/workflow.go",
            "expected workflow.go #1: {searched}"
        );
        assert_eq!(
            searched["hits"][0]["symbol"],
            "ValidateComponentApproval",
            "expected exact AST function #1: {searched}"
        );
        assert_eq!(searched["hits"][0]["start_line"], 4);

        let ranked = execute(RepoIndexInput {
            root: root.clone(),
            action: "rank".into(),
            path: None,
            query: Some("构件审批状态流转".into()),
            keywords: None,
            kind: None,
            languages: None,
            exported_only: None,
            focus_files: None,
            focus_query: None,
            refresh: Some(false),
            limit: Some(5),
            max_bytes: None,
        })?;
        assert_eq!(
            ranked["hits"][0]["file"],
            "internal/approval/workflow.go",
            "expected workflow.go #1 in rank: {ranked}"
        );

        unsafe {
            std::env::remove_var("OMP_INDEX_DIR");
        }
        Ok(())
    }

    #[test]
    fn repo_index_pagerank_map_focus_query_beats_noisy_vendor_crates() -> Result<()> {
        let _guard = INDEX_ENV_LOCK.lock().unwrap();
        let cache_dir = tempfile::tempdir()?;
        let repo = tempfile::tempdir()?;
        let root = repo.path().canonicalize()?;
        unsafe {
            std::env::set_var("OMP_INDEX_DIR", cache_dir.path());
        }

        fs::create_dir_all(root.join("src"))?;
        fs::create_dir_all(root.join("crates/big_vendor/src"))?;

        fs::write(
            root.join("src/index_engine.rs"),
            "pub struct IndexEngine;\nimpl IndexEngine {\n    pub fn run_bm25_query(&self) -> usize { 42 }\n}\n",
        )?;
        fs::write(
            root.join("src/caller.rs"),
            "use crate::index_engine::IndexEngine;\npub fn serve_search(e: &IndexEngine) -> usize {\n    e.run_bm25_query()\n}\n",
        )?;

        // Create noisy multi-symbol subcrate files that previously dominated flat centrality.
        for i in 0..5 {
            let mut body = String::new();
            for j in 0..20 {
                body.push_str(&format!(
                    "pub fn vendor_helper_{i}_{j}(x: usize) -> usize {{ x + {j} }}\n"
                ));
            }
            fs::write(root.join(format!("crates/big_vendor/src/mod_{i}.rs")), body)?;
        }

        let map = execute(RepoIndexInput {
            root: root.clone(),
            action: "map".into(),
            path: None,
            query: None,
            keywords: None,
            kind: None,
            languages: None,
            exported_only: None,
            focus_files: None,
            focus_query: Some("index_engine run_bm25_query".into()),
            refresh: Some(true),
            limit: Some(10),
            max_bytes: Some(1_200),
        })?;
        let text = map["map"].as_str().unwrap();
        let src_pos = text
            .find("src/")
            .expect("focused src/ directory must appear in repo_map");
        if let Some(vendor_pos) = text.find("crates/big_vendor/src/") {
            assert!(
                src_pos < vendor_pos,
                "src/ should appear before crates/big_vendor/src/ in focused map:\n{text}"
            );
        }
        assert!(text.contains("index_engine.rs"), "missing index_engine.rs:\n{text}");
        assert!(text.contains("caller.rs"), "missing caller.rs neighbor:\n{text}");

        unsafe {
            std::env::remove_var("OMP_INDEX_DIR");
        }
        Ok(())
    }

    #[test]
    fn repo_index_uncapped_references_and_rrf_warm_lsp_fusion() -> Result<()> {
        let _guard = INDEX_ENV_LOCK.lock().unwrap();
        let cache_dir = tempfile::tempdir()?;
        let repo = tempfile::tempdir()?;
        let root = repo.path().canonicalize()?;
        unsafe {
            std::env::set_var("OMP_INDEX_DIR", cache_dir.path());
        }

        fs::create_dir_all(root.join("src"))?;
        fs::write(
            root.join("src/target.rs"),
            "/// Core ledger structure for deduplication.\npub struct TargetStruct {\n    pub count: usize,\n}\n",
        )?;

        // File with >700 unique identifiers before a trailing reference to `TargetStruct`
        // (would have been truncated by the old 500-token cap).
        let mut big = String::from("use crate::target::TargetStruct;\n\npub fn many_tokens() -> usize {\n    let mut acc = 0;\n");
        for i in 0..720 {
            big.push_str(&format!("    let unique_ident_token_{i:04} = {i};\n    acc += unique_ident_token_{i:04};\n"));
        }
        big.push_str("    let _holder = TargetStruct { count: acc };\n    acc\n}\n");
        fs::write(root.join("src/large_user.rs"), big)?;

        let refs = execute(RepoIndexInput {
            root: root.clone(),
            action: "references".into(),
            path: None,
            query: Some("TargetStruct".into()),
            keywords: None,
            kind: None,
            languages: None,
            exported_only: None,
            focus_files: None,
            focus_query: None,
            refresh: Some(true),
            limit: Some(20),
            max_bytes: None,
        })?;
        assert!(
            refs["references"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["file"] == "src/large_user.rs" && r["enclosing_symbol"] == "many_tokens"),
            "expected trailing reference in large_user.rs: {refs}"
        );

        let warm_lsp = vec![WarmLspSymbol {
            rel_path: "src/target.rs".into(),
            name: "TargetStruct".into(),
            container: None,
            kind: Some(23),
            start_line: 2,
            end_line: 4,
            server: "rust-analyzer".into(),
        }];
        let fused = execute_with_warm_lsp(
            RepoIndexInput {
                root: root.clone(),
                action: "search".into(),
                path: None,
                query: Some("TargetStruct".into()),
                keywords: None,
                kind: None,
                languages: None,
                exported_only: None,
                focus_files: None,
                focus_query: None,
                refresh: Some(false),
                limit: Some(5),
                max_bytes: None,
            },
            &warm_lsp,
            &["rust-analyzer".to_owned()],
        )?;
        assert_eq!(fused["hits"][0]["file"], "src/target.rs");
        let sources = fused["hits"][0]["sources"].as_array().unwrap();
        assert!(sources.iter().any(|s| s == "chunk_bm25"), "{fused}");
        assert!(sources.iter().any(|s| s == "symbol"), "{fused}");
        assert!(sources.iter().any(|s| s == "warm_lsp"), "{fused}");

        // Scoped `symbols` listing works without `query` when `path` filter is set.
        let scoped = execute(RepoIndexInput {
            root: root.clone(),
            action: "symbols".into(),
            path: Some(PathBuf::from("src")),
            query: None,
            keywords: None,
            kind: None,
            languages: None,
            exported_only: Some(true),
            focus_files: None,
            focus_query: None,
            refresh: Some(false),
            limit: Some(10),
            max_bytes: None,
        })?;
        assert!(
            scoped["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["name"] == "TargetStruct"),
            "expected TargetStruct in scoped symbols list: {scoped}"
        );

        unsafe {
            std::env::remove_var("OMP_INDEX_DIR");
        }
        Ok(())
    }
}
