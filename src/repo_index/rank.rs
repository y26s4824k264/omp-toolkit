//! Query & ranking engines for `repo_index`:
//! - Architectural Repo Map (Directed Def->Ref Graph + Personalized PageRank)
//! - Cross-repo FTS5 + exact/prefix/bilingual Symbol Search
//! - AST-Chunk BM25F Ranking (column-weighted SQLite FTS5 + CJK bigrams)
//! - Unified Multi-Way RRF `search` (AST-Chunk BM25F + Symbols + Zero-Wait Warm LSP)
//! - Fast static Cross-File References (without LSP startup)

use std::{
    collections::{HashMap, HashSet},
    fmt::Write as _,
    fs,
    path::Path,
};

use anyhow::{Result, bail};
use rayon::prelude::*;
use regex::Regex;
use rusqlite::{Connection, params};
use serde_json::{Value, json};

use crate::lsp::WarmLspSymbol;

use super::{
    db::{extract_cjk_bigrams, is_cjk, split_identifier_tokens},
    extract::MAX_TOKENS_PER_FILE,
};

const QUERY_FILLER_WORDS: &[&str] = &[
    "where",
    "how",
    "what",
    "when",
    "which",
    "does",
    "find",
    "search",
    "locate",
    "show",
    "logic",
    "code",
    "file",
    "function",
    "method",
    "implementation",
    "the",
    "and",
    "for",
    "with",
    "from",
    "into",
    "that",
    "this",
    "哪里",
    "怎么",
    "如何",
    "查找",
    "搜索",
    "逻辑",
    "代码",
    "实现",
    "函数",
    "方法",
    "文件",
];

pub(super) const GENERIC_FILE_STEMS: &[&str] = &[
    "mod", "lib", "main", "index", "types", "type", "utils", "util", "helper", "helpers",
    "error", "errors", "config", "common", "base", "test", "tests", "spec", "init", "readme",
];

#[derive(Debug, Clone)]
pub(super) struct FileRow {
    pub(super) id: i64,
    pub(super) rel_path: String,
    pub(super) lang: String,
    #[allow(dead_code)]
    pub(super) line_count: u32,
    pub(super) imports: Vec<String>,
    pub(super) tokens: HashSet<String>,
}

#[derive(Debug, Clone)]
pub(super) struct SymRow {
    #[allow(dead_code)]
    pub(super) file_id: i64,
    pub(super) name: String,
    pub(super) parent_name: Option<String>,
    pub(super) kind: String,
    pub(super) start_line: u32,
    pub(super) end_line: u32,
    pub(super) exported: bool,
}

#[derive(Debug, Clone)]
struct ParsedQuery {
    raw_query: String,
    terms: Vec<String>,
    match_terms: Vec<String>,
    fts_and_expr: Option<String>,
    fts_or_expr: String,
    mentions_test: bool,
}

#[derive(Debug, Clone)]
struct ChunkHit {
    file_id: i64,
    rel_path: String,
    lang: String,
    symbol_name: Option<String>,
    parent_name: Option<String>,
    kind: String,
    signature: String,
    start_line: u32,
    end_line: u32,
    exported: bool,
    preview: String,
    score: f64,
    matched_terms: Vec<String>,
}

#[derive(Debug, Clone)]
struct SymbolHit {
    file_id: i64,
    rel_path: String,
    lang: String,
    name: String,
    parent_name: Option<String>,
    kind: String,
    signature: String,
    start_line: u32,
    end_line: u32,
    exported: bool,
    score: f64,
    exact_match: bool,
    prefix_match: bool,
}

/// Build a compact architectural Repo Map ranked by a directed Def->Ref dependency graph
/// and Personalized PageRank (`focus_files` + `focus_query` seeded via path, symbols, and BM25F chunks).
#[allow(clippy::too_many_arguments)]
pub fn build_repo_map(
    conn: &Connection,
    canonical_root: Option<&Path>,
    path_prefix: Option<&str>,
    languages: Option<&[String]>,
    focus_files: Option<&[String]>,
    focus_query: Option<&str>,
    max_files: usize,
    max_bytes: usize,
) -> Result<Value> {
    let files = load_filtered_files(conn, path_prefix, languages)?;
    let symbols = load_symbols_for_files(conn, &files)?;

    if files.is_empty() {
        return Ok(json!({
            "shown_files": 0,
            "total_files": 0,
            "total_symbols": 0,
            "map": "\n[repo_map: showing 0 of 0 indexed files, 0 symbols]",
        }));
    }

    let n = files.len();
    let mut syms_by_file: HashMap<i64, Vec<&SymRow>> = HashMap::new();
    for sym in &symbols {
        syms_by_file.entry(sym.file_id).or_default().push(sym);
    }

    let mut idx_by_file_id: HashMap<i64, usize> = HashMap::with_capacity(n);
    let mut idx_by_path: HashMap<&str, usize> = HashMap::with_capacity(n);
    for (idx, f) in files.iter().enumerate() {
        idx_by_file_id.insert(f.id, idx);
        idx_by_path.insert(f.rel_path.as_str(), idx);
    }

    let has_root_src = files.iter().any(|f| is_root_primary_path(&f.rel_path));

    // Build symbol -> defining files map & distinctive file stem -> file indices.
    let mut sym_defs: HashMap<&str, Vec<(usize, bool)>> = HashMap::new();
    for sym in &symbols {
        if sym.name.len() < 3 {
            continue;
        }
        if let Some(&dst_idx) = idx_by_file_id.get(&sym.file_id) {
            sym_defs
                .entry(sym.name.as_str())
                .or_default()
                .push((dst_idx, sym.exported));
        }
    }
    sym_defs.retain(|_, defs| {
        defs.sort_unstable();
        defs.dedup();
        defs.len() <= 16
    });

    let mut stem_to_files: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, f) in files.iter().enumerate() {
        if let Some(stem) = Path::new(&f.rel_path)
            .file_stem()
            .and_then(|s| s.to_str())
            .map(str::to_ascii_lowercase)
            && stem.len() >= 4
            && !GENERIC_FILE_STEMS.contains(&stem.as_str())
        {
            stem_to_files.entry(stem).or_default().push(idx);
        }
    }
    stem_to_files.retain(|_, list| list.len() <= 8);

    // Count document frequency across files for rarity weighting of edges.
    let mut token_df: HashMap<&str, usize> = HashMap::new();
    for f in &files {
        for tok in &f.tokens {
            *token_df.entry(tok.as_str()).or_insert(0) += 1;
        }
    }
    let total_docs = n as f64;

    // Directed dependency graph: src_idx -> dst_idx (src references symbol/module defined in dst).
    let mut outgoing: Vec<Vec<(usize, f64)>> = vec![Vec::new(); n];
    let mut incoming: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (src_idx, f) in files.iter().enumerate() {
        let mut raw_edges: HashMap<usize, f64> = HashMap::new();
        for tok in &f.tokens {
            if let Some(defs) = sym_defs.get(tok.as_str()) {
                let df = token_df.get(tok.as_str()).copied().unwrap_or(1) as f64;
                let idf = ((total_docs + 1.0) / (df + 1.0)).ln().clamp(0.4, 4.0);
                for &(dst_idx, exported) in defs {
                    if dst_idx != src_idx {
                        let w = idf * if exported { 1.5 } else { 0.6 };
                        *raw_edges.entry(dst_idx).or_insert(0.0) += w;
                    }
                }
            }
        }
        for imp in &f.imports {
            let imp_lower = imp.to_ascii_lowercase();
            for seg in imp_lower
                .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .filter(|s| s.len() >= 4)
            {
                if let Some(targets) = stem_to_files.get(seg) {
                    for &dst_idx in targets {
                        if dst_idx != src_idx {
                            *raw_edges.entry(dst_idx).or_insert(0.0) += 1.5;
                        }
                    }
                }
            }
        }
        if !raw_edges.is_empty() {
            let mut edges: Vec<(usize, f64)> = raw_edges
                .into_iter()
                .map(|(dst, raw_w)| (dst, (1.0 + raw_w).ln().max(0.1)))
                .collect();
            let weight_sum: f64 = edges.iter().map(|(_, w)| *w).sum();
            if weight_sum > 0.0 {
                for (dst, w) in &mut edges {
                    *w /= weight_sum;
                    incoming[*dst].push(src_idx);
                }
            }
            outgoing[src_idx] = edges;
        }
    }

    // Architectural prior per file (with optional zero-token co-edit hotspot prior).
    let exp_priors = canonical_root
        .map(crate::experience::file_priors)
        .unwrap_or_default();
    let mut arch_prior = vec![1.0f64; n];
    for (idx, f) in files.iter().enumerate() {
        let exported_top = syms_by_file
            .get(&f.id)
            .map_or(0usize, |list| {
                list.iter()
                    .filter(|s| s.exported && s.parent_name.is_none())
                    .count()
            });
        let base = arch_path_prior(&f.rel_path, has_root_src, false);
        let sym_density = 1.0 + (exported_top.min(20) as f64) * 0.06;
        let len_factor = 1.0 + ((f.line_count as f64).ln_1p() * 0.04);
        let exp_boost = 1.0 + exp_priors.get(&f.rel_path).copied().unwrap_or(0.0);
        arch_prior[idx] = base * sym_density * len_factor * exp_boost;
    }

    // Build personalization seed vector from `focus_files` + `focus_query`.
    let mut seed = vec![0.0f64; n];
    let focus_set: HashSet<String> = focus_files
        .unwrap_or(&[])
        .iter()
        .map(|s| normalize_rel(s))
        .filter(|s| !s.is_empty())
        .collect();

    for focus_path in &focus_set {
        if let Some(&idx) = idx_by_path.get(focus_path.as_str()) {
            seed[idx] += 120.0;
            for &(dst, _) in &outgoing[idx] {
                seed[dst] += 18.0;
            }
            for &src in &incoming[idx] {
                seed[src] += 18.0;
            }
        }
    }

    if let Some(fq) = focus_query.map(str::trim).filter(|s| !s.is_empty()) {
        let pq = parse_search_query(Some(fq), None);
        let lang_set = normalize_lang_filter(languages);

        // 1. Seed from AST-chunk BM25F hits
        if let Ok(chunk_hits) = query_chunks_bm25(
            conn,
            &pq,
            None,
            false,
            path_prefix,
            lang_set.as_ref(),
            has_root_src,
            50,
        ) {
            let mut best_chunk_by_file: HashMap<usize, f64> = HashMap::new();
            for ch in chunk_hits {
                if let Some(&idx) = idx_by_file_id.get(&ch.file_id) {
                    best_chunk_by_file
                        .entry(idx)
                        .and_modify(|prev| *prev = prev.max(ch.score))
                        .or_insert(ch.score);
                }
            }
            for (idx, ch_score) in best_chunk_by_file {
                seed[idx] += (ch_score * 2.5).clamp(8.0, 80.0);
            }
        }

        // 2. Seed from symbol matches
        if let Ok(sym_hits) = search_symbols_ranked(
            conn,
            fq,
            None,
            false,
            path_prefix,
            lang_set.as_ref(),
            40,
        ) {
            let mut best_sym_by_file: HashMap<usize, f64> = HashMap::new();
            for sh in sym_hits {
                if let Some(&idx) = idx_by_file_id.get(&sh.file_id) {
                    best_sym_by_file
                        .entry(idx)
                        .and_modify(|prev| *prev = prev.max(sh.score))
                        .or_insert(sh.score);
                }
            }
            for (idx, sh_score) in best_sym_by_file {
                seed[idx] += (sh_score * 0.4).clamp(6.0, 50.0);
            }
        }

        // 3. Strong path token / CJK match seeding
        let path_terms: Vec<&str> = pq
            .terms
            .iter()
            .map(String::as_str)
            .filter(|t| t.chars().count() >= 2)
            .collect();
        if !path_terms.is_empty() {
            for (idx, f) in files.iter().enumerate() {
                let path_lower = f.rel_path.to_ascii_lowercase();
                let mut matched = 0usize;
                for &term in &path_terms {
                    if path_lower.contains(term) {
                        matched += 1;
                    }
                }
                if matched > 0 {
                    seed[idx] += (matched as f64) * 28.0;
                    if matched >= 2 {
                        seed[idx] += 35.0;
                    }
                }
            }
        }
    }

    // Normalize prior and personalization vector, then run 15 iterations of Personalized PageRank.
    let prior_sum: f64 = arch_prior.iter().sum::<f64>().max(1e-9);
    let prior_norm: Vec<f64> = arch_prior.iter().map(|v| v / prior_sum).collect();

    let seed_sum: f64 = seed.iter().sum();
    let is_focused = seed_sum > 0.0;
    let personalization: Vec<f64> = if is_focused {
        seed.iter()
            .zip(&prior_norm)
            .map(|(&s, &pr)| 0.92 * (s / seed_sum) + 0.08 * pr)
            .collect()
    } else {
        prior_norm.clone()
    };

    let damping = if is_focused { 0.55 } else { 0.82 };
    let mut pr = personalization.clone();
    let mut next = vec![0.0f64; n];
    for _ in 0..15 {
        next.fill(0.0);
        let mut dangling_mass = 0.0f64;
        for (src_idx, edges) in outgoing.iter().enumerate() {
            let rank_val = pr[src_idx];
            if edges.is_empty() {
                dangling_mass += rank_val;
            } else {
                for &(dst_idx, w) in edges {
                    next[dst_idx] += damping * rank_val * w;
                }
            }
        }
        let teleport_coeff = (1.0 - damping) + damping * dangling_mass;
        for i in 0..n {
            next[i] += teleport_coeff * personalization[i];
        }
        std::mem::swap(&mut pr, &mut next);
    }

    let mut scored: Vec<(&FileRow, f64)> = files
        .iter()
        .enumerate()
        .map(|(idx, file)| {
            let score = if is_focused {
                pr[idx] * 1000.0 * arch_prior[idx].sqrt() + seed[idx] * 0.5
            } else {
                pr[idx] * 1000.0 * arch_prior[idx]
            };
            (file, score)
        })
        .collect();

    scored.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.rel_path.cmp(&b.0.rel_path))
    });

    let selected: Vec<(&FileRow, f64)> = scored.into_iter().take(max_files).collect();

    // Group selected files by parent directory, ordering directories by their highest-scoring file
    // so focused modules always appear first within `max_bytes` instead of being shadowed alphabetically.
    let mut by_dir: HashMap<String, Vec<(&FileRow, f64)>> = HashMap::new();
    for (f, s) in selected {
        let dir = Path::new(&f.rel_path)
            .parent()
            .and_then(|p| p.to_str())
            .filter(|d| !d.is_empty())
            .unwrap_or(".")
            .to_owned();
        by_dir.entry(dir).or_default().push((f, s));
    }

    struct DirGroup<'a> {
        dir: String,
        top_score: f64,
        entries: Vec<(&'a FileRow, f64)>,
    }
    let mut dir_groups: Vec<DirGroup<'_>> = by_dir
        .into_iter()
        .map(|(dir, mut entries)| {
            entries.sort_by(|a, b| {
                b.1.partial_cmp(&a.1)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.0.rel_path.cmp(&b.0.rel_path))
            });
            let top_score = entries.first().map_or(0.0, |e| e.1);
            DirGroup {
                dir,
                top_score,
                entries,
            }
        })
        .collect();
    dir_groups.sort_by(|a, b| {
        b.top_score
            .partial_cmp(&a.top_score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.dir.cmp(&b.dir))
    });

    let mut map_text = String::new();
    let mut shown_files = 0usize;
    let footer_reserve = 120usize;
    let budget = max_bytes.saturating_sub(footer_reserve).max(400);

    'outer: for group in dir_groups {
        let header = format!("{}/\n", group.dir);
        if map_text.len() + header.len() > budget {
            break;
        }
        map_text.push_str(&header);
        for (file, _) in group.entries {
            let basename = Path::new(&file.rel_path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(&file.rel_path);
            let syms = syms_by_file.get(&file.id).map_or(&[][..], Vec::as_slice);
            let rendered_syms = format_map_symbols(syms, 8);
            let line = if rendered_syms.is_empty() {
                format!("  {basename} ({}L, {})\n", file.line_count, file.lang)
            } else {
                format!(
                    "  {basename} ({}L) — {rendered_syms}\n",
                    file.line_count
                )
            };
            if map_text.len() + line.len() > budget {
                break 'outer;
            }
            map_text.push_str(&line);
            shown_files += 1;
        }
    }

    let total_symbols = symbols.len();
    let _ = write!(
        map_text,
        "\n[repo_map: showing {shown_files} of {} indexed files, {total_symbols} symbols]",
        files.len()
    );

    Ok(json!({
        "shown_files": shown_files,
        "total_files": files.len(),
        "total_symbols": total_symbols,
        "map": map_text,
    }))
}

fn format_map_symbols(syms: &[&SymRow], max_syms: usize) -> String {
    let mut top: Vec<&SymRow> = syms.iter().copied().filter(|s| s.parent_name.is_none()).collect();
    if top.is_empty() {
        top = syms.to_vec();
    }
    top.sort_by(|a, b| {
        b.exported
            .cmp(&a.exported)
            .then_with(|| kind_priority(&a.kind).cmp(&kind_priority(&b.kind)))
            .then_with(|| a.start_line.cmp(&b.start_line))
    });
    let mut out = Vec::with_capacity(top.len().min(max_syms));
    for s in top.into_iter().take(max_syms) {
        let tag = short_kind_label(&s.kind);
        out.push(format!("{tag} {}", s.name));
    }
    out.join(", ")
}

pub(super) fn kind_priority(kind: &str) -> u8 {
    match kind {
        "struct" | "class" | "interface" | "trait" | "enum" => 0,
        "function" | "method" => 1,
        "type" | "impl" => 2,
        _ => 3,
    }
}

fn short_kind_label(kind: &str) -> &str {
    match kind {
        "function" => "fn",
        "method" => "method",
        "struct" => "struct",
        "class" => "class",
        "interface" => "iface",
        "trait" => "trait",
        "enum" => "enum",
        "type" => "type",
        "const" => "const",
        _ => kind,
    }
}

/// Cross-repository symbol search using FTS5 (camelCase/snake_case + CJK bigrams) + exact/prefix/substring ranking.
#[allow(clippy::too_many_arguments)]
pub fn search_symbols(
    conn: &Connection,
    query: &str,
    kind: Option<&str>,
    exported_only: bool,
    path_prefix: Option<&str>,
    languages: Option<&[String]>,
    limit: usize,
    max_bytes: usize,
) -> Result<Value> {
    let q = query.trim();
    let lang_set = normalize_lang_filter(languages);
    if q.is_empty() {
        if path_prefix.is_none() && kind.is_none() && !exported_only && lang_set.is_none() {
            bail!("`query` (or a `path`/`kind`/`languages` filter) is required for repo_index action='symbols'");
        }
        return list_symbols_filtered(
            conn,
            kind,
            exported_only,
            path_prefix,
            lang_set.as_ref(),
            limit,
            max_bytes,
        );
    }
    let ranked = search_symbols_ranked(
        conn,
        q,
        kind,
        exported_only,
        path_prefix,
        lang_set.as_ref(),
        limit.max(60),
    )?;

    let total_matched = ranked.len();
    let budget = max_bytes.saturating_sub(256).max(512);
    let mut used_bytes = 0usize;
    let mut items = Vec::new();
    for hit in ranked.into_iter().take(limit) {
        let v = json!({
            "file": hit.rel_path,
            "language": hit.lang,
            "name": hit.name,
            "parent": hit.parent_name,
            "kind": hit.kind,
            "start_line": hit.start_line,
            "end_line": hit.end_line,
            "signature": clip_line(&hit.signature, 140),
            "exported": hit.exported,
        });
        let entry_bytes = serde_json::to_string(&v).map(|s| s.len() + 1).unwrap_or(0);
        if used_bytes + entry_bytes > budget && !items.is_empty() {
            break;
        }
        used_bytes += entry_bytes;
        items.push(v);
    }

    Ok(json!({
        "query": q,
        "total_matched": total_matched,
        "count": items.len(),
        "items": items,
    }))
}

#[allow(clippy::too_many_arguments)]
fn list_symbols_filtered(
    conn: &Connection,
    kind: Option<&str>,
    exported_only: bool,
    path_prefix: Option<&str>,
    lang_set: Option<&HashSet<String>>,
    limit: usize,
    max_bytes: usize,
) -> Result<Value> {
    let prefix_norm = path_prefix.map(normalize_rel);
    let mut stmt = conn.prepare(
        "SELECT f.rel_path, f.lang, s.name, s.parent_name, s.kind, s.signature,
                s.start_line, s.end_line, s.exported
         FROM symbols s
         JOIN files f ON f.id = s.file_id
         ORDER BY s.exported DESC, f.rel_path ASC, s.start_line ASC",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, String>(5)?,
            row.get::<_, u32>(6)?,
            row.get::<_, u32>(7)?,
            row.get::<_, i64>(8)? != 0,
        ))
    })?;

    let budget = max_bytes.saturating_sub(256).max(512);
    let mut used_bytes = 0usize;
    let mut total_matched = 0usize;
    let mut items = Vec::new();
    for row in rows {
        let (rel_path, lang, name, parent, sym_kind, sig, start, end, exported) = row?;
        if !matches_filters(
            &rel_path,
            &lang,
            &sym_kind,
            exported,
            kind,
            exported_only,
            prefix_norm.as_deref(),
            lang_set,
        ) {
            continue;
        }
        total_matched += 1;
        if items.len() >= limit {
            continue;
        }
        let v = json!({
            "file": rel_path,
            "language": lang,
            "name": name,
            "parent": parent,
            "kind": sym_kind,
            "start_line": start,
            "end_line": end,
            "signature": clip_line(&sig, 140),
            "exported": exported,
        });
        let entry_bytes = serde_json::to_string(&v).map(|s| s.len() + 1).unwrap_or(0);
        if used_bytes + entry_bytes > budget && !items.is_empty() {
            continue;
        }
        used_bytes += entry_bytes;
        items.push(v);
    }

    Ok(json!({
        "query": "",
        "total_matched": total_matched,
        "count": items.len(),
        "items": items,
    }))
}

fn search_symbols_ranked(
    conn: &Connection,
    query: &str,
    kind: Option<&str>,
    exported_only: bool,
    path_prefix: Option<&str>,
    lang_set: Option<&HashSet<String>>,
    max_candidates: usize,
) -> Result<Vec<SymbolHit>> {
    let q = query.trim();
    if q.is_empty() {
        return Ok(Vec::new());
    }
    let q_lower = q.to_ascii_lowercase();
    let prefix_norm = path_prefix.map(normalize_rel);
    let mut candidates: HashMap<i64, SymbolHit> = HashMap::new();

    // 1. Direct SQL name match (exact, prefix, substring)
    let like_pat = format!("%{}%", q_lower.replace('%', "\\%").replace('_', "\\_"));
    {
        let mut stmt = conn.prepare(
            "SELECT s.id, s.file_id, f.rel_path, f.lang, s.name, s.parent_name, s.kind, s.signature,
                    s.start_line, s.end_line, s.exported
             FROM symbols s
             JOIN files f ON f.id = s.file_id
             WHERE lower(s.name) LIKE ?1 ESCAPE '\\'
             LIMIT 300",
        )?;
        let rows = stmt.query_map(params![&like_pat], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, u32>(8)?,
                row.get::<_, u32>(9)?,
                row.get::<_, i64>(10)? != 0,
            ))
        })?;
        for row in rows {
            let (id, file_id, rel_path, lang, name, parent, sym_kind, sig, start, end, exported) =
                row?;
            if !matches_filters(
                &rel_path,
                &lang,
                &sym_kind,
                exported,
                kind,
                exported_only,
                prefix_norm.as_deref(),
                lang_set,
            ) {
                continue;
            }
            let (score, exact, prefix) = score_symbol_match(&name, &q_lower, q, exported, 0.0);
            candidates.insert(
                id,
                SymbolHit {
                    file_id,
                    rel_path,
                    lang,
                    name,
                    parent_name: parent,
                    kind: sym_kind,
                    signature: sig,
                    start_line: start,
                    end_line: end,
                    exported,
                    score,
                    exact_match: exact,
                    prefix_match: prefix,
                },
            );
        }
    }

    // 2. FTS5 search over split camelCase/snake_case tokens, CJK bigrams, signature, and path.
    let pq = parse_search_query(Some(q), None);
    let mut fts_exprs: Vec<(String, f64)> = Vec::new();
    if let Some(ref and_expr) = pq.fts_and_expr {
        fts_exprs.push((and_expr.clone(), 1.25));
    }
    if !pq.fts_or_expr.is_empty() {
        fts_exprs.push((pq.fts_or_expr.clone(), 0.85));
    }

    for (fts_expr, stage_mult) in fts_exprs {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT s.id, s.file_id, f.rel_path, f.lang, s.name, s.parent_name, s.kind, s.signature,
                    s.start_line, s.end_line, s.exported, bm25(symbols_search)
             FROM symbols_search
             JOIN symbols s ON s.id = symbols_search.symbol_id
             JOIN files f ON f.id = s.file_id
             WHERE symbols_search MATCH ?1
             ORDER BY bm25(symbols_search)
             LIMIT 200",
        ) && let Ok(rows) = stmt.query_map(params![&fts_expr], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, u32>(8)?,
                row.get::<_, u32>(9)?,
                row.get::<_, i64>(10)? != 0,
                row.get::<_, f64>(11).unwrap_or(0.0),
            ))
        }) {
            for row in rows.flatten() {
                let (
                    id,
                    file_id,
                    rel_path,
                    lang,
                    name,
                    parent,
                    sym_kind,
                    sig,
                    start,
                    end,
                    exported,
                    bm25,
                ) = row;
                if !matches_filters(
                    &rel_path,
                    &lang,
                    &sym_kind,
                    exported,
                    kind,
                    exported_only,
                    prefix_norm.as_deref(),
                    lang_set,
                ) {
                    continue;
                }
                let fts_bonus = (-bm25).clamp(0.1, 25.0) * stage_mult;
                let (score, exact, prefix) =
                    score_symbol_match(&name, &q_lower, q, exported, fts_bonus);
                candidates
                    .entry(id)
                    .and_modify(|prev| {
                        if score > prev.score {
                            prev.score = score;
                        }
                        prev.exact_match |= exact;
                        prev.prefix_match |= prefix;
                    })
                    .or_insert(SymbolHit {
                        file_id,
                        rel_path,
                        lang,
                        name,
                        parent_name: parent,
                        kind: sym_kind,
                        signature: sig,
                        start_line: start,
                        end_line: end,
                        exported,
                        score,
                        exact_match: exact,
                        prefix_match: prefix,
                    });
            }
        }
    }

    let mut ranked: Vec<SymbolHit> = candidates.into_values().collect();
    ranked.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.rel_path.cmp(&b.rel_path))
            .then_with(|| a.start_line.cmp(&b.start_line))
    });
    ranked.truncate(max_candidates);
    Ok(ranked)
}

fn score_symbol_match(
    name: &str,
    q_lower: &str,
    q_exact: &str,
    exported: bool,
    fts_bonus: f64,
) -> (f64, bool, bool) {
    let name_lower = name.to_ascii_lowercase();
    let mut score = fts_bonus;
    let mut exact = false;
    let mut prefix = false;
    if name == q_exact {
        score += 120.0;
        exact = true;
    } else if name_lower == q_lower {
        score += 95.0;
        exact = true;
    } else if name_lower.starts_with(q_lower) {
        score += 65.0;
        prefix = true;
    } else if name_lower.contains(q_lower) {
        score += 40.0;
    }
    if exported {
        score += 15.0;
    }
    (score, exact, prefix)
}

/// AST-Chunk BM25F file & passage ranking (sub-5ms SQLite FTS5 query, reading only the top-K
/// winning files from disk to render focused passage windows).
#[allow(clippy::too_many_arguments)]
pub fn rank_lexical_idf(
    conn: &Connection,
    canonical_root: &Path,
    query: Option<&str>,
    raw_keywords: Option<&[String]>,
    path_prefix: Option<&str>,
    languages: Option<&[String]>,
    limit: usize,
    max_bytes: usize,
) -> Result<Value> {
    let pq = parse_search_query(query, raw_keywords);
    if pq.terms.is_empty() && pq.match_terms.is_empty() {
        bail!("provide `query` or `keywords` for repo_index action='rank'");
    }
    let lang_set = normalize_lang_filter(languages);
    let has_root_src = workspace_has_root_src(conn);
    let files_scanned: usize = conn
        .query_row("SELECT COUNT(*) FROM files", [], |r| r.get::<_, i64>(0))
        .unwrap_or(0) as usize;

    let chunk_hits = query_chunks_bm25(
        conn,
        &pq,
        None,
        false,
        path_prefix,
        lang_set.as_ref(),
        has_root_src,
        180,
    )?;

    if chunk_hits.is_empty() {
        return rank_lexical_fallback(
            conn,
            canonical_root,
            &pq,
            path_prefix,
            languages,
            limit,
            max_bytes,
        );
    }

    // Group winning chunks by file_id.
    struct FileGroup {
        rel_path: String,
        lang: String,
        chunks: Vec<ChunkHit>,
        score: f64,
    }
    let mut by_file: HashMap<i64, FileGroup> = HashMap::new();
    for ch in chunk_hits {
        let entry = by_file.entry(ch.file_id).or_insert_with(|| FileGroup {
            rel_path: ch.rel_path.clone(),
            lang: ch.lang.clone(),
            chunks: Vec::new(),
            score: 0.0,
        });
        entry.chunks.push(ch);
    }
    let mut groups: Vec<FileGroup> = by_file
        .into_values()
        .map(|mut g| {
            g.chunks.sort_by(|a, b| {
                b.score
                    .partial_cmp(&a.score)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.start_line.cmp(&b.start_line))
            });
            let s0 = g.chunks.first().map_or(0.0, |c| c.score);
            let s1 = g.chunks.get(1).map_or(0.0, |c| c.score);
            let s2 = g.chunks.get(2).map_or(0.0, |c| c.score);
            g.score = s0 + 0.35 * s1 + 0.15 * s2;
            g
        })
        .collect();
    groups.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.rel_path.cmp(&b.rel_path))
    });

    let total_hits = groups.len();
    let budget = max_bytes.saturating_sub(256).max(512);
    let mut used_bytes = 0usize;
    let mut hit_results = Vec::new();

    for group in groups.into_iter().take(limit) {
        let abs = canonical_root.join(&group.rel_path);
        let source_opt = fs::read_to_string(&abs).ok();
        let all_lines: Vec<&str> = source_opt
            .as_deref()
            .map(|s| s.lines().collect())
            .unwrap_or_default();

        let mut matched_kw_set: HashSet<String> = HashSet::new();
        let mut windows = Vec::new();
        for ch in group.chunks.iter().take(2) {
            for t in &ch.matched_terms {
                matched_kw_set.insert(t.clone());
            }
            let enclosing = format_chunk_symbol(ch.parent_name.as_deref(), ch.symbol_name.as_deref());
            let (win_start, win_end, snippet) = extract_chunk_snippet(
                &all_lines,
                ch.start_line,
                ch.end_line,
                &pq.match_terms,
                &ch.preview,
                8,
            );
            windows.push(json!({
                "start_line": win_start,
                "end_line": win_end,
                "enclosing_symbol": enclosing,
                "kind": ch.kind,
                "signature": clip_line(&ch.signature, 120),
                "score": (ch.score * 100.0).round() / 100.0,
                "snippet": snippet,
            }));
        }

        let mut matched_keywords: Vec<String> = matched_kw_set.into_iter().collect();
        matched_keywords.sort();
        let total_matches = group.chunks.len();

        let build_hit = |wins: Vec<Value>| {
            json!({
                "file": group.rel_path,
                "language": group.lang,
                "score": (group.score * 100.0).round() / 100.0,
                "matched_keywords": matched_keywords,
                "total_matches": total_matches,
                "windows": wins,
            })
        };

        let full_entry = build_hit(windows);
        let full_bytes = serde_json::to_string(&full_entry)
            .map(|s| s.len() + 1)
            .unwrap_or(0);
        if used_bytes + full_bytes <= budget || hit_results.is_empty() {
            used_bytes += full_bytes;
            hit_results.push(full_entry);
            continue;
        }
        let compact = build_hit(Vec::new());
        let compact_bytes = serde_json::to_string(&compact)
            .map(|s| s.len() + 1)
            .unwrap_or(0);
        if used_bytes + compact_bytes <= budget {
            hit_results.push(compact);
        }
        break;
    }

    Ok(json!({
        "keywords": pq.terms,
        "files_scanned": files_scanned,
        "matched_files": total_hits,
        "total_hits": total_hits,
        "count": hit_results.len(),
        "hits": hit_results,
    }))
}

/// Bounded fallback for rare punctuation/operator queries that FTS5 unicode61 strips.
fn rank_lexical_fallback(
    conn: &Connection,
    canonical_root: &Path,
    pq: &ParsedQuery,
    path_prefix: Option<&str>,
    languages: Option<&[String]>,
    limit: usize,
    max_bytes: usize,
) -> Result<Value> {
    let keywords: Vec<String> = if !pq.match_terms.is_empty() {
        pq.match_terms.clone()
    } else if !pq.raw_query.trim().is_empty() {
        vec![pq.raw_query.trim().to_ascii_lowercase()]
    } else {
        Vec::new()
    };
    if keywords.is_empty() {
        return Ok(json!({
            "keywords": [],
            "files_scanned": 0,
            "matched_files": 0,
            "total_hits": 0,
            "count": 0,
            "hits": [],
        }));
    }

    let files = load_filtered_files(conn, path_prefix, languages)?;
    let files_scanned = files.len();

    struct FallbackFileHit {
        file: FileRow,
        matches: usize,
        matched_lines: Vec<(usize, Vec<usize>)>,
        source: String,
    }
    let hits: Vec<FallbackFileHit> = files
        .into_par_iter()
        .filter_map(|file| {
            let abs = canonical_root.join(&file.rel_path);
            let source = fs::read_to_string(&abs).ok()?;
            let mut matched_lines = Vec::new();
            let mut total_hits = 0usize;
            for (idx, line) in source.lines().enumerate() {
                let lower = line.to_ascii_lowercase();
                let mut line_kws = Vec::new();
                for (k_idx, kw) in keywords.iter().enumerate() {
                    if lower.contains(kw.as_str()) {
                        total_hits += 1;
                        line_kws.push(k_idx);
                    }
                }
                if !line_kws.is_empty() {
                    matched_lines.push((idx + 1, line_kws));
                }
            }
            if total_hits == 0 {
                return None;
            }
            Some(FallbackFileHit {
                file,
                matches: total_hits,
                matched_lines,
                source,
            })
        })
        .collect();

    let mut sorted = hits;
    sorted.sort_by(|a, b| {
        b.matches
            .cmp(&a.matches)
            .then_with(|| a.file.rel_path.cmp(&b.file.rel_path))
    });
    let total_hits = sorted.len();
    let idf = vec![1.0f64; keywords.len()];
    let budget = max_bytes.saturating_sub(256).max(512);
    let mut used_bytes = 0usize;
    let mut out = Vec::new();

    for hit in sorted.into_iter().take(limit) {
        let syms = load_symbols_for_file_id(conn, hit.file.id).unwrap_or_default();
        let all_lines: Vec<&str> = hit.source.lines().collect();
        let windows = build_passage_windows(&all_lines, &hit.matched_lines, &idf, &syms, 2);
        let entry = json!({
            "file": hit.file.rel_path,
            "language": hit.file.lang,
            "score": hit.matches as f64,
            "matched_keywords": keywords,
            "total_matches": hit.matches,
            "windows": windows,
        });
        let entry_bytes = serde_json::to_string(&entry).map(|s| s.len() + 1).unwrap_or(0);
        if used_bytes + entry_bytes > budget && !out.is_empty() {
            break;
        }
        used_bytes += entry_bytes;
        out.push(entry);
    }

    Ok(json!({
        "keywords": keywords,
        "files_scanned": files_scanned,
        "matched_files": total_hits,
        "total_hits": total_hits,
        "count": out.len(),
        "hits": out,
    }))
}

/// Unified multi-way Reciprocal Rank Fusion (`action = "search"`):
/// fuses ① AST-chunk BM25F (`chunks_search`), ② cross-repo symbol definitions (`symbols_search`),
/// ③ zero-wait warm `LspPool` `workspace/symbol` hits, and ④ architectural centrality priors.
#[allow(clippy::too_many_arguments)]
pub fn search_hybrid(
    conn: &Connection,
    canonical_root: &Path,
    query: Option<&str>,
    raw_keywords: Option<&[String]>,
    kind: Option<&str>,
    exported_only: bool,
    path_prefix: Option<&str>,
    languages: Option<&[String]>,
    warm_lsp: &[WarmLspSymbol],
    warm_lsp_servers: &[String],
    limit: usize,
    max_bytes: usize,
) -> Result<Value> {
    let pq = parse_search_query(query, raw_keywords);
    if pq.terms.is_empty() && pq.match_terms.is_empty() {
        bail!("provide `query` or `keywords` for repo_index action='search'");
    }
    let lang_set = normalize_lang_filter(languages);
    let prefix_norm = path_prefix.map(normalize_rel);
    let has_root_src = workspace_has_root_src(conn);

    // 1. Ranked AST-chunk BM25F candidates
    let chunk_hits = query_chunks_bm25(
        conn,
        &pq,
        kind,
        exported_only,
        path_prefix,
        lang_set.as_ref(),
        has_root_src,
        60,
    )?;

    // 2. Ranked symbol definition candidates
    let sym_query = query
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| pq.terms.join(" "));
    let sym_hits = search_symbols_ranked(
        conn,
        &sym_query,
        kind,
        exported_only,
        path_prefix,
        lang_set.as_ref(),
        60,
    )?;

    #[derive(Debug, Clone)]
    struct FusedCandidate {
        rel_path: String,
        lang: String,
        symbol_name: Option<String>,
        parent_name: Option<String>,
        kind: String,
        signature: String,
        start_line: u32,
        end_line: u32,
        exported: bool,
        preview: String,
        rrf_score: f64,
        sources: Vec<&'static str>,
    }

    let mut fused: Vec<FusedCandidate> = Vec::new();
    const RRF_K: f64 = 40.0;

    let find_matching_slot =
        |fused: &[FusedCandidate], rel_path: &str, sym_name: Option<&str>, start_line: u32| {
            fused.iter().position(|cand| {
                if cand.rel_path != rel_path {
                    return false;
                }
                if let (Some(a), Some(b)) = (cand.symbol_name.as_deref(), sym_name)
                    && a == b
                    && cand.start_line.abs_diff(start_line) <= 15
                {
                    return true;
                }
                cand.start_line.abs_diff(start_line) <= 3
            })
        };

    // Way 1: AST-chunk BM25F
    for (rank0, ch) in chunk_hits.into_iter().enumerate() {
        let contrib = 1.15 / (RRF_K + (rank0 + 1) as f64);
        if let Some(slot) =
            find_matching_slot(&fused, &ch.rel_path, ch.symbol_name.as_deref(), ch.start_line)
        {
            let c = &mut fused[slot];
            c.rrf_score += contrib;
            if !c.sources.contains(&"chunk_bm25") {
                c.sources.push("chunk_bm25");
            }
        } else {
            fused.push(FusedCandidate {
                rel_path: ch.rel_path,
                lang: ch.lang,
                symbol_name: ch.symbol_name,
                parent_name: ch.parent_name,
                kind: ch.kind,
                signature: ch.signature,
                start_line: ch.start_line,
                end_line: ch.end_line,
                exported: ch.exported,
                preview: ch.preview,
                rrf_score: contrib,
                sources: vec!["chunk_bm25"],
            });
        }
    }

    // Way 2: Symbol definitions
    for (rank0, sh) in sym_hits.into_iter().enumerate() {
        let mut contrib = 1.10 / (RRF_K + (rank0 + 1) as f64);
        if sh.exact_match {
            contrib += 0.015;
        } else if sh.prefix_match {
            contrib += 0.006;
        }
        if let Some(slot) =
            find_matching_slot(&fused, &sh.rel_path, Some(&sh.name), sh.start_line)
        {
            let c = &mut fused[slot];
            c.rrf_score += contrib;
            if c.symbol_name.is_none() {
                c.symbol_name = Some(sh.name);
                c.parent_name = sh.parent_name;
                c.kind = sh.kind;
                c.signature = sh.signature;
                c.exported = sh.exported;
            }
            if !c.sources.contains(&"symbol") {
                c.sources.push("symbol");
            }
        } else {
            fused.push(FusedCandidate {
                rel_path: sh.rel_path,
                lang: sh.lang,
                symbol_name: Some(sh.name),
                parent_name: sh.parent_name,
                kind: sh.kind,
                signature: sh.signature,
                start_line: sh.start_line,
                end_line: sh.end_line,
                exported: sh.exported,
                preview: String::new(),
                rrf_score: contrib,
                sources: vec!["symbol"],
            });
        }
    }

    // Way 3: Zero-wait warm LSP workspace/symbol results
    let mut lsp_rank = 0usize;
    for ls in warm_lsp {
        let rel = normalize_rel(&ls.rel_path);
        if let Some(ref p) = prefix_norm
            && !rel.starts_with(p)
        {
            continue;
        }
        let kind_label = lsp_symbol_kind_name(ls.kind);
        if let Some(kf) = kind
            && !kind_label.eq_ignore_ascii_case(kf.trim())
        {
            continue;
        }
        let lang = infer_lang_from_path(&rel);
        if let Some(ref langs) = lang_set
            && !langs.contains(&lang)
        {
            continue;
        }
        lsp_rank += 1;
        let contrib = 0.95 / (RRF_K + lsp_rank as f64);
        if let Some(slot) = find_matching_slot(&fused, &rel, Some(&ls.name), ls.start_line) {
            let c = &mut fused[slot];
            c.rrf_score += contrib;
            if !c.sources.contains(&"warm_lsp") {
                c.sources.push("warm_lsp");
            }
        } else {
            fused.push(FusedCandidate {
                rel_path: rel,
                lang,
                symbol_name: Some(ls.name.clone()),
                parent_name: ls.container.clone(),
                kind: kind_label.to_owned(),
                signature: ls.name.clone(),
                start_line: ls.start_line,
                end_line: ls.end_line.max(ls.start_line),
                exported: true,
                preview: String::new(),
                rrf_score: contrib,
                sources: vec!["warm_lsp"],
            });
        }
    }

    // Apply mild architectural tie-breaking priors + silent co-edit hotspot prior (0 extra prompt bytes).
    let exp_priors = crate::experience::file_priors(canonical_root);
    for cand in &mut fused {
        let mut mult = 1.0f64;
        if has_root_src && is_root_primary_path(&cand.rel_path) {
            mult *= 1.08;
        } else if has_root_src && is_secondary_subcrate_path(&cand.rel_path) {
            mult *= 0.90;
        }
        if !pq.mentions_test && is_test_path(&cand.rel_path) {
            mult *= 0.65;
        }
        if cand.exported {
            mult *= 1.04;
        }
        if let Some(&bonus) = exp_priors.get(&cand.rel_path) {
            mult *= 1.0 + bonus;
        }
        cand.rrf_score *= mult;
    }

    fused.sort_by(|a, b| {
        b.rrf_score
            .partial_cmp(&a.rrf_score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.rel_path.cmp(&b.rel_path))
            .then_with(|| a.start_line.cmp(&b.start_line))
    });

    let total_candidates = fused.len();
    let budget = max_bytes.saturating_sub(256).max(512);
    let mut used_bytes = 0usize;
    let mut file_cache: HashMap<String, Option<String>> = HashMap::new();
    let mut hits = Vec::new();

    for cand in fused.into_iter().take(limit) {
        let source_opt = file_cache
            .entry(cand.rel_path.clone())
            .or_insert_with(|| fs::read_to_string(canonical_root.join(&cand.rel_path)).ok());
        let all_lines: Vec<&str> = source_opt
            .as_deref()
            .map(|s| s.lines().collect())
            .unwrap_or_default();
        let (_, _, snippet) = extract_chunk_snippet(
            &all_lines,
            cand.start_line,
            cand.end_line,
            &pq.match_terms,
            &cand.preview,
            7,
        );

        let entry = json!({
            "file": cand.rel_path,
            "language": cand.lang,
            "symbol": cand.symbol_name,
            "parent": cand.parent_name,
            "kind": cand.kind,
            "start_line": cand.start_line,
            "end_line": cand.end_line,
            "signature": clip_line(&cand.signature, 140),
            "exported": cand.exported,
            "rrf_score": (cand.rrf_score * 10_000.0).round() / 10_000.0,
            "sources": cand.sources,
            "snippet": snippet,
        });
        let entry_bytes = serde_json::to_string(&entry).map(|s| s.len() + 1).unwrap_or(0);
        if used_bytes + entry_bytes > budget && !hits.is_empty() {
            break;
        }
        used_bytes += entry_bytes;
        hits.push(entry);
    }

    Ok(json!({
        "action": "search",
        "query": pq.raw_query,
        "terms": pq.terms,
        "warm_lsp_servers": warm_lsp_servers,
        "total_candidates": total_candidates,
        "count": hits.len(),
        "hits": hits,
    }))
}

#[allow(clippy::too_many_arguments)]
fn query_chunks_bm25(
    conn: &Connection,
    pq: &ParsedQuery,
    kind: Option<&str>,
    exported_only: bool,
    path_prefix: Option<&str>,
    lang_set: Option<&HashSet<String>>,
    has_root_src: bool,
    candidate_limit: usize,
) -> Result<Vec<ChunkHit>> {
    if pq.fts_or_expr.is_empty() {
        return Ok(Vec::new());
    }
    let prefix_norm = path_prefix.map(normalize_rel);
    let mut by_chunk: HashMap<i64, ChunkHit> = HashMap::new();

    let mut stages: Vec<(String, i64, f64)> = Vec::new();
    if let Some(ref and_expr) = pq.fts_and_expr {
        stages.push((and_expr.clone(), 80, 1.30));
    }
    stages.push((pq.fts_or_expr.clone(), 160, 1.0));

    // `chunks_search` has 6 columns: chunk_id (UNINDEXED), file_id (UNINDEXED),
    // rel_path, symbol_terms, doc_sig_terms, body_terms.
    const SQL: &str = "SELECT c.id, c.file_id, f.rel_path, f.lang, c.symbol_name, c.parent_name,
                              c.kind, c.signature, c.start_line, c.end_line, c.exported, c.preview,
                              bm25(chunks_search, 0.0, 0.0, 10.0, 8.0, 4.0, 1.2)
                       FROM chunks_search
                       JOIN chunks c ON c.id = chunks_search.chunk_id
                       JOIN files f ON f.id = c.file_id
                       WHERE chunks_search MATCH ?1
                       ORDER BY bm25(chunks_search, 0.0, 0.0, 10.0, 8.0, 4.0, 1.2)
                       LIMIT ?2";

    let mut stmt = conn.prepare(SQL)?;
    let raw_lower = pq.raw_query.trim().to_ascii_lowercase();

    for (expr, stage_limit, stage_mult) in stages {
        let Ok(rows) = stmt.query_map(params![&expr, stage_limit], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, u32>(8)?,
                row.get::<_, u32>(9)?,
                row.get::<_, i64>(10)? != 0,
                row.get::<_, String>(11)?,
                row.get::<_, f64>(12).unwrap_or(0.0),
            ))
        }) else {
            continue;
        };

        for row in rows.flatten() {
            let (
                chunk_id,
                file_id,
                rel_path,
                lang,
                symbol_name,
                parent_name,
                ch_kind,
                signature,
                start_line,
                end_line,
                exported,
                preview,
                raw_bm25,
            ) = row;

            if !matches_filters(
                &rel_path,
                &lang,
                &ch_kind,
                exported,
                kind,
                exported_only,
                prefix_norm.as_deref(),
                lang_set,
            ) {
                continue;
            }

            let base_bm25 = (-raw_bm25).clamp(0.05, 80.0);
            let path_lower = rel_path.to_ascii_lowercase();
            let sym_lower = symbol_name
                .as_deref()
                .map(str::to_ascii_lowercase)
                .unwrap_or_default();
            let meta_haystack = format!(
                "{path_lower} {sym_lower} {} {}",
                signature.to_ascii_lowercase(),
                preview.to_ascii_lowercase()
            );

            let mut matched_terms = Vec::new();
            let mut path_hits = 0usize;
            for term in &pq.terms {
                if meta_haystack.contains(term.as_str()) {
                    matched_terms.push(term.clone());
                }
                if path_lower.contains(term.as_str()) {
                    path_hits += 1;
                }
            }

            let coverage_mult = 1.0 + 0.25 * (matched_terms.len().min(8) as f64);
            let mut score = base_bm25 * stage_mult * coverage_mult;

            if !raw_lower.is_empty() && !sym_lower.is_empty() {
                if sym_lower == raw_lower {
                    score += 35.0;
                } else if sym_lower.starts_with(&raw_lower) {
                    score += 18.0;
                }
            }
            if path_hits > 0 {
                score += (path_hits as f64) * 4.0;
            }
            if exported {
                score *= 1.08;
            }
            let prior = arch_path_prior(&rel_path, has_root_src, pq.mentions_test);
            score *= prior.clamp(0.35, 1.30);

            by_chunk
                .entry(chunk_id)
                .and_modify(|prev| {
                    if score > prev.score {
                        prev.score = score;
                    }
                })
                .or_insert(ChunkHit {
                    file_id,
                    rel_path,
                    lang,
                    symbol_name,
                    parent_name,
                    kind: ch_kind,
                    signature,
                    start_line,
                    end_line,
                    exported,
                    preview,
                    score,
                    matched_terms,
                });
        }
    }

    let mut hits: Vec<ChunkHit> = by_chunk.into_values().collect();
    hits.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.rel_path.cmp(&b.rel_path))
            .then_with(|| a.start_line.cmp(&b.start_line))
    });
    hits.truncate(candidate_limit);
    Ok(hits)
}

fn build_passage_windows(
    all_lines: &[&str],
    matched_lines: &[(usize, Vec<usize>)],
    idf: &[f64],
    syms: &[SymRow],
    max_windows: usize,
) -> Vec<Value> {
    if all_lines.is_empty() || matched_lines.is_empty() {
        return Vec::new();
    }
    let total = all_lines.len();
    let mut clusters: Vec<(usize, usize, f64)> = Vec::new();
    for (line_no, kw_idxs) in matched_lines {
        let line_weight: f64 = kw_idxs
            .iter()
            .map(|&k| idf.get(k).copied().unwrap_or(1.0))
            .sum();
        if let Some(last) = clusters.last_mut()
            && *line_no <= last.1 + 4
            && (*line_no - last.0) <= 8
        {
            last.1 = *line_no;
            last.2 += line_weight;
        } else {
            clusters.push((*line_no, *line_no, line_weight));
        }
    }
    clusters.sort_by(|a, b| {
        b.2.partial_cmp(&a.2)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });
    clusters.truncate(max_windows);

    clusters
        .into_iter()
        .map(|(start, end, _)| {
            let win_start = start.saturating_sub(2).max(1);
            let win_end = (end + 2).min(total).min(win_start + 9);
            let enclosing = find_enclosing_symbol(syms, start as u32);
            let mut snippet = String::new();
            for lno in win_start..=win_end {
                let raw = all_lines[lno - 1].trim_end_matches('\r');
                let clipped = clip_line(raw, 140);
                let _ = writeln!(snippet, "{lno}: {clipped}");
            }
            json!({
                "start_line": win_start,
                "end_line": win_end,
                "enclosing_symbol": enclosing,
                "snippet": snippet.trim_end(),
            })
        })
        .collect()
}

/// Extract a crisp line-numbered snippet from a winning AST chunk, centering on the highest-matching
/// line inside `[doc_start..=end_line]` while falling back cleanly to the stored `preview`.
fn extract_chunk_snippet(
    all_lines: &[&str],
    start_line: u32,
    end_line: u32,
    match_terms: &[String],
    fallback_preview: &str,
    max_lines: usize,
) -> (u32, u32, String) {
    if all_lines.is_empty() {
        return (start_line, end_line, fallback_preview.to_owned());
    }
    let total = all_lines.len() as u32;
    let s_clamped = start_line.clamp(1, total);
    let e_clamped = end_line.clamp(s_clamped, total);
    // Include up to 5 preceding comment lines when scanning for query matches (e.g. doc comments).
    let scan_start = s_clamped.saturating_sub(5).max(1);
    let scan_end = e_clamped.min(scan_start.saturating_add(160));

    let mut best_line = s_clamped;
    let mut best_hits = 0usize;
    if !match_terms.is_empty() {
        for lno in scan_start..=scan_end {
            let lower = all_lines[(lno - 1) as usize].to_ascii_lowercase();
            let hits = match_terms
                .iter()
                .filter(|t| lower.contains(t.as_str()))
                .count();
            if hits > best_hits {
                best_hits = hits;
                best_line = lno;
            }
        }
    }

    let win_start = if best_hits > 0 {
        best_line.saturating_sub(1).max(scan_start)
    } else {
        s_clamped
    };
    let win_end = (win_start + (max_lines as u32).saturating_sub(1)).min(e_clamped.max(win_start));

    let mut snippet = String::new();
    for lno in win_start..=win_end {
        let raw = all_lines[(lno - 1) as usize].trim_end_matches('\r');
        let clipped = clip_line(raw, 140);
        let _ = writeln!(snippet, "{lno}: {clipped}");
    }
    (win_start, win_end, snippet.trim_end().to_owned())
}

/// Zero-LSP static cross-file symbol references.
#[allow(clippy::too_many_arguments)]
pub fn find_references(
    conn: &Connection,
    canonical_root: &Path,
    symbol: &str,
    path_prefix: Option<&str>,
    languages: Option<&[String]>,
    limit: usize,
    max_bytes: usize,
) -> Result<Value> {
    let sym = symbol.trim();
    if sym.is_empty() {
        bail!("`query` (symbol name) is required for repo_index action='references'");
    }
    let files = load_filtered_files(conn, path_prefix, languages)?;

    let mut def_stmt = conn.prepare(
        "SELECT f.rel_path, s.name, s.parent_name, s.kind, s.start_line, s.end_line, s.signature
         FROM symbols s
         JOIN files f ON f.id = s.file_id
         WHERE s.name = ?1
         ORDER BY s.exported DESC, f.rel_path ASC, s.start_line ASC",
    )?;
    let prefix_norm = path_prefix.map(normalize_rel);
    let budget = max_bytes.saturating_sub(256).max(512);
    let def_budget = (budget / 3).max(256);
    let mut used_bytes = 0usize;
    let mut defs: Vec<Value> = Vec::new();
    for (file, name, parent, kind, start, end, sig) in def_stmt
        .query_map(params![sym], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, u32>(4)?,
                row.get::<_, u32>(5)?,
                row.get::<_, String>(6)?,
            ))
        })?
        .flatten()
        .filter(|(rel, ..)| prefix_norm.as_deref().is_none_or(|p| rel.starts_with(p)))
        .take(15)
    {
        let entry = json!({
            "file": file,
            "name": name,
            "parent": parent,
            "kind": kind,
            "start_line": start,
            "end_line": end,
            "signature": clip_line(&sig, 120),
        });
        let entry_bytes = serde_json::to_string(&entry)
            .map(|s| s.len() + 1)
            .unwrap_or(0);
        if used_bytes + entry_bytes > def_budget && !defs.is_empty() {
            break;
        }
        used_bytes += entry_bytes;
        defs.push(entry);
    }

    let escaped = regex::escape(sym);
    let pattern = Regex::new(&format!(r"\b{escaped}\b"))?;

    // Fast pre-filter using uncapped token_set (up to MAX_TOKENS_PER_FILE = 4096).
    let candidate_files: Vec<&FileRow> = files
        .iter()
        .filter(|f| sym.len() < 3 || f.tokens.contains(sym) || f.tokens.len() >= MAX_TOKENS_PER_FILE)
        .collect();

    let mut raw_refs: Vec<(bool, String, i64, usize, String)> = candidate_files
        .par_iter()
        .flat_map(|file| {
            let abs = canonical_root.join(&file.rel_path);
            let Ok(source) = fs::read_to_string(&abs) else {
                return Vec::new();
            };
            let is_test = is_test_path(&file.rel_path);
            let mut hits = Vec::new();
            for (idx, line) in source.lines().enumerate() {
                if pattern.is_match(line) {
                    hits.push((
                        is_test,
                        file.rel_path.clone(),
                        file.id,
                        idx + 1,
                        clip_line(line.trim(), 140),
                    ));
                    if hits.len() >= 25 {
                        break;
                    }
                }
            }
            hits
        })
        .collect();

    raw_refs.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.3.cmp(&b.3))
    });
    let total_references = raw_refs.len();
    raw_refs.truncate(limit);

    let mut sym_cache: HashMap<i64, Vec<SymRow>> = HashMap::new();
    let mut references = Vec::with_capacity(raw_refs.len());
    for (_, rel_path, file_id, line_no, text) in raw_refs {
        let syms = sym_cache
            .entry(file_id)
            .or_insert_with(|| load_symbols_for_file_id(conn, file_id).unwrap_or_default());
        let enclosing = find_enclosing_symbol(syms, line_no as u32);
        let entry = json!({
            "file": rel_path,
            "line": line_no,
            "enclosing_symbol": enclosing,
            "text": text,
        });
        let entry_bytes = serde_json::to_string(&entry)
            .map(|s| s.len() + 1)
            .unwrap_or(0);
        if used_bytes + entry_bytes > budget && !references.is_empty() {
            break;
        }
        used_bytes += entry_bytes;
        references.push(entry);
    }

    Ok(json!({
        "symbol": sym,
        "definitions": defs,
        "total_references": total_references,
        "count": references.len(),
        "references": references,
    }))
}

/// Fast read-only cached index summary for `session-start` hook (never walks disk).
pub fn read_cached_map_hint(conn: &Connection, max_bytes: usize) -> Option<String> {
    let total_files: usize = conn
        .query_row("SELECT COUNT(*) FROM files", [], |r| r.get::<_, i64>(0))
        .ok()? as usize;
    if total_files == 0 {
        return None;
    }
    let total_symbols: usize = conn
        .query_row("SELECT COUNT(*) FROM symbols", [], |r| r.get::<_, i64>(0))
        .ok()? as usize;

    let mut stmt = conn
        .prepare(
            "SELECT f.rel_path, COUNT(s.id) AS cnt
             FROM files f
             LEFT JOIN symbols s ON s.file_id = f.id AND s.exported = 1 AND s.parent_name IS NULL
             GROUP BY f.id
             ORDER BY cnt DESC, f.line_count DESC
             LIMIT 6",
        )
        .ok()?;
    let hot: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .ok()?
        .flatten()
        .collect();

    let mut out = format!("Index: {total_files} files, {total_symbols} symbols");
    if !hot.is_empty() {
        let _ = write!(out, " (hot: {})", hot.join(", "));
    }
    if out.len() > max_bytes {
        let cut = out.floor_char_boundary(max_bytes.saturating_sub(3));
        out.truncate(cut);
        out.push_str("...");
    }
    Some(out)
}

fn parse_search_query(query: Option<&str>, raw_keywords: Option<&[String]>) -> ParsedQuery {
    let raw_query = query.unwrap_or("").trim().to_owned();
    let mut raw_terms: Vec<String> = Vec::new();
    let mut match_terms: Vec<String> = Vec::new();
    let mut seen_raw: HashSet<String> = HashSet::new();
    let mut seen_match: HashSet<String> = HashSet::new();

    let mut push_term = |t: String| {
        if !t.is_empty() && seen_raw.insert(t.clone()) {
            raw_terms.push(t);
        }
    };
    let mut push_match = |t: String| {
        if !t.is_empty() && seen_match.insert(t.clone()) {
            match_terms.push(t);
        }
    };

    if let Some(kws) = raw_keywords {
        for raw in kws {
            let trimmed = raw.trim().to_ascii_lowercase();
            if trimmed.chars().count() >= 2 {
                push_match(trimmed.clone());
            }
            for bg in extract_cjk_bigrams(raw, 24) {
                push_term(bg.clone());
                push_match(bg);
            }
            for tok in split_identifier_tokens(raw) {
                if !tok.chars().all(is_cjk) && tok.chars().count() >= 2 {
                    push_term(tok.clone());
                    push_match(tok);
                }
            }
        }
    }

    if !raw_query.is_empty() {
        for word in raw_query.split_whitespace() {
            let clean = word
                .trim_matches(|c: char| !c.is_alphanumeric() && c != '_')
                .to_ascii_lowercase();
            if clean.chars().count() >= 2 {
                push_match(clean.clone());
                if clean.is_ascii() {
                    push_term(clean);
                }
            }
        }
        for bg in extract_cjk_bigrams(&raw_query, 32) {
            push_term(bg.clone());
            push_match(bg);
        }
        for tok in split_identifier_tokens(&raw_query) {
            if !tok.chars().all(is_cjk) && tok.chars().count() >= 2 {
                push_term(tok.clone());
                push_match(tok);
            }
        }
    }

    // Strip conversational filler words only when at least one substantive term remains.
    let filtered: Vec<String> = raw_terms
        .iter()
        .filter(|t| !QUERY_FILLER_WORDS.contains(&t.as_str()))
        .cloned()
        .collect();
    let mut terms = if filtered.is_empty() {
        raw_terms
    } else {
        filtered
    };
    terms.truncate(18);
    match_terms.truncate(24);

    let mentions_test = terms
        .iter()
        .any(|t| t == "test" || t == "tests" || t == "spec" || t.contains("test"));

    // Build safe FTS5 terms: prefix match `"tok"*` for ASCII tokens >= 3 chars,
    // exact `"tok"` for 2-char ASCII or CJK bigrams/chars.
    let mut fts_tokens: Vec<String> = Vec::new();
    let mut seen_fts: HashSet<String> = HashSet::new();
    for term in &terms {
        let clean: String = term
            .chars()
            .filter(|c| c.is_alphanumeric() || is_cjk(*c))
            .collect();
        if clean.is_empty() {
            continue;
        }
        let expr = if clean.is_ascii() && clean.len() >= 3 {
            format!("\"{clean}\"*")
        } else {
            format!("\"{clean}\"")
        };
        if seen_fts.insert(expr.clone()) {
            fts_tokens.push(expr);
            if fts_tokens.len() >= 16 {
                break;
            }
        }
    }

    let fts_and_expr = if (2..=6).contains(&fts_tokens.len()) {
        Some(fts_tokens.join(" AND "))
    } else {
        None
    };
    let fts_or_expr = fts_tokens.join(" OR ");

    ParsedQuery {
        raw_query,
        terms,
        match_terms,
        fts_and_expr,
        fts_or_expr,
        mentions_test,
    }
}

fn workspace_has_root_src(conn: &Connection) -> bool {
    conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM files
            WHERE rel_path LIKE 'src/%'
               OR rel_path LIKE 'app/%'
               OR rel_path LIKE 'pkg/%'
               OR rel_path LIKE 'internal/%'
               OR rel_path LIKE 'cmd/%'
               OR rel_path LIKE 'server/%'
        )",
        [],
        |r| r.get::<_, i64>(0),
    )
    .unwrap_or(0)
        != 0
}

fn is_root_primary_path(rel_path: &str) -> bool {
    let lower = rel_path.to_ascii_lowercase();
    lower.starts_with("src/")
        || lower.starts_with("app/")
        || lower.starts_with("pkg/")
        || lower.starts_with("internal/")
        || lower.starts_with("cmd/")
        || lower.starts_with("server/")
        || lower.starts_with("client/")
        || lower.starts_with("lib/")
}

fn is_secondary_subcrate_path(rel_path: &str) -> bool {
    let lower = rel_path.to_ascii_lowercase();
    lower.starts_with("crates/")
        || lower.starts_with("packages/")
        || lower.starts_with("modules/")
        || lower.starts_with("submodules/")
}

fn arch_path_prior(rel_path: &str, has_root_src: bool, mentions_test: bool) -> f64 {
    let lower = rel_path.to_ascii_lowercase();
    let mut prior = if lower.starts_with("vendor/")
        || lower.starts_with("third_party/")
        || lower.starts_with("extern/")
        || lower.starts_with("examples/")
        || lower.starts_with("benches/")
        || lower.starts_with("fixtures/")
        || lower.starts_with("testdata/")
        || lower.contains("/vendor/")
        || lower.contains("/third_party/")
    {
        0.25
    } else if has_root_src && is_secondary_subcrate_path(&lower) {
        0.45
    } else if has_root_src && is_root_primary_path(&lower) {
        1.25
    } else {
        1.0
    };

    if !mentions_test && is_test_path(rel_path) {
        prior *= 0.30;
    }
    prior
}

fn format_chunk_symbol(parent: Option<&str>, symbol: Option<&str>) -> Option<String> {
    match (parent, symbol) {
        (Some(p), Some(s)) => Some(format!("{p}::{s}")),
        (None, Some(s)) => Some(s.to_owned()),
        _ => None,
    }
}

fn lsp_symbol_kind_name(kind: Option<u64>) -> &'static str {
    match kind.unwrap_or(0) {
        5 => "class",
        6 => "method",
        11 => "interface",
        12 => "function",
        14 => "const",
        22 | 10 => "enum",
        23 => "struct",
        2..=4 => "module",
        _ => "symbol",
    }
}

fn infer_lang_from_path(rel_path: &str) -> String {
    match Path::new(rel_path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "rs" => "rust",
        "ts" | "mts" | "cts" => "typescript",
        "tsx" => "tsx",
        "js" | "mjs" | "cjs" => "javascript",
        "jsx" => "jsx",
        "py" | "pyi" => "python",
        "go" => "go",
        "vue" => "vue",
        "java" => "java",
        "c" | "h" => "c",
        "cc" | "cpp" | "cxx" | "hpp" | "hh" => "cpp",
        other => other,
    }
    .to_owned()
}

pub(super) fn load_filtered_files(
    conn: &Connection,
    path_prefix: Option<&str>,
    languages: Option<&[String]>,
) -> Result<Vec<FileRow>> {
    let prefix_norm = path_prefix.map(normalize_rel);
    let lang_set = normalize_lang_filter(languages);
    let mut stmt = conn.prepare(
        "SELECT id, rel_path, lang, line_count, imports_json, token_set FROM files ORDER BY rel_path",
    )?;
    let rows = stmt.query_map([], |row| {
        let imports_raw: String = row.get(4)?;
        let token_raw: String = row.get(5)?;
        let imports: Vec<String> = serde_json::from_str(&imports_raw).unwrap_or_default();
        let tokens: HashSet<String> = token_raw
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        Ok(FileRow {
            id: row.get(0)?,
            rel_path: row.get(1)?,
            lang: row.get(2)?,
            line_count: row.get::<_, i64>(3)? as u32,
            imports,
            tokens,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        let file = row?;
        if let Some(ref p) = prefix_norm
            && !file.rel_path.starts_with(p)
        {
            continue;
        }
        if let Some(ref langs) = lang_set
            && !langs.contains(&file.lang.to_ascii_lowercase())
        {
            continue;
        }
        out.push(file);
    }
    Ok(out)
}

fn load_symbols_for_files(conn: &Connection, files: &[FileRow]) -> Result<Vec<SymRow>> {
    let allowed: HashSet<i64> = files.iter().map(|f| f.id).collect();
    let mut stmt = conn.prepare(
        "SELECT file_id, name, parent_name, kind, start_line, end_line, exported
         FROM symbols",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(SymRow {
            file_id: row.get(0)?,
            name: row.get(1)?,
            parent_name: row.get(2)?,
            kind: row.get(3)?,
            start_line: row.get::<_, i64>(4)? as u32,
            end_line: row.get::<_, i64>(5)? as u32,
            exported: row.get::<_, i64>(6)? != 0,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        let sym = row?;
        if allowed.contains(&sym.file_id) {
            out.push(sym);
        }
    }
    Ok(out)
}

pub(super) fn load_symbols_for_file_id(conn: &Connection, file_id: i64) -> Result<Vec<SymRow>> {
    let mut stmt = conn.prepare(
        "SELECT file_id, name, parent_name, kind, start_line, end_line, exported
         FROM symbols WHERE file_id = ?1 ORDER BY start_line ASC",
    )?;
    let rows = stmt.query_map(params![file_id], |row| {
        Ok(SymRow {
            file_id: row.get(0)?,
            name: row.get(1)?,
            parent_name: row.get(2)?,
            kind: row.get(3)?,
            start_line: row.get::<_, i64>(4)? as u32,
            end_line: row.get::<_, i64>(5)? as u32,
            exported: row.get::<_, i64>(6)? != 0,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub(super) fn find_enclosing_symbol(syms: &[SymRow], line_no: u32) -> Option<String> {
    syms.iter()
        .filter(|s| s.start_line <= line_no && line_no <= s.end_line)
        .min_by_key(|s| s.end_line.saturating_sub(s.start_line))
        .map(|s| match &s.parent_name {
            Some(parent) => format!("{parent}::{}", s.name),
            None => s.name.clone(),
        })
}

#[allow(clippy::too_many_arguments)]
fn matches_filters(
    rel_path: &str,
    lang: &str,
    sym_kind: &str,
    exported: bool,
    kind_filter: Option<&str>,
    exported_only: bool,
    prefix_norm: Option<&str>,
    lang_set: Option<&HashSet<String>>,
) -> bool {
    if exported_only && !exported {
        return false;
    }
    if let Some(k) = kind_filter
        && !sym_kind.eq_ignore_ascii_case(k.trim())
    {
        return false;
    }
    if let Some(p) = prefix_norm
        && !rel_path.starts_with(p)
    {
        return false;
    }
    if let Some(langs) = lang_set
        && !langs.contains(&lang.to_ascii_lowercase())
    {
        return false;
    }
    true
}

fn normalize_lang_filter(languages: Option<&[String]>) -> Option<HashSet<String>> {
    let list = languages?;
    if list.is_empty() {
        return None;
    }
    Some(
        list.iter()
            .map(|l| l.trim().to_ascii_lowercase())
            .filter(|l| !l.is_empty())
            .collect(),
    )
}

pub(super) fn normalize_rel(raw: &str) -> String {
    raw.trim()
        .replace('\\', "/")
        .trim_start_matches("./")
        .trim_end_matches('/')
        .to_owned()
}

pub(super) fn is_test_path(rel_path: &str) -> bool {
    let lower = rel_path.to_ascii_lowercase();
    lower.contains("/test/")
        || lower.contains("/tests/")
        || lower.starts_with("tests/")
        || lower.contains("__tests__")
        || lower.contains(".test.")
        || lower.contains(".spec.")
        || lower.ends_with("_test.go")
        || lower.ends_with("_test.rs")
        || lower.ends_with("_test.py")
}

pub(super) fn clip_line(line: &str, max_bytes: usize) -> String {
    if line.len() <= max_bytes {
        return line.to_owned();
    }
    let cut = line.floor_char_boundary(max_bytes);
    format!("{}…", &line[..cut])
}
