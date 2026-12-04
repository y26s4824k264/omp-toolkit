//! Query & ranking engines for `repo_index`:
//! - Architectural Repo Map (inbound symbol centrality + focus boost)
//! - Cross-repo FTS5 + exact/prefix Symbol Search
//! - Zero-embedding Lexical IDF File & Passage Ranking (inspired by OMP `jfind`)
//! - Fast static Cross-File References (without LSP startup)

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt::Write as _,
    fs,
    path::Path,
};

use anyhow::{Result, bail};
use rayon::prelude::*;
use regex::Regex;
use rusqlite::{Connection, params};
use serde_json::{Value, json};

use super::db::split_identifier_tokens;

#[derive(Debug, Clone)]
struct FileRow {
    id: i64,
    rel_path: String,
    lang: String,
    line_count: u32,
    imports: Vec<String>,
    tokens: HashSet<String>,
}

#[derive(Debug, Clone)]
struct SymRow {
    file_id: i64,
    name: String,
    parent_name: Option<String>,
    kind: String,
    start_line: u32,
    end_line: u32,
    exported: bool,
}

/// Build a compact architectural Repo Map ranked by inbound symbol centrality and optional focus.
#[allow(clippy::too_many_arguments)]
pub fn build_repo_map(
    conn: &Connection,
    path_prefix: Option<&str>,
    languages: Option<&[String]>,
    focus_files: Option<&[String]>,
    focus_query: Option<&str>,
    max_files: usize,
    max_bytes: usize,
) -> Result<Value> {
    let files = load_filtered_files(conn, path_prefix, languages)?;
    let symbols = load_symbols_for_files(conn, &files)?;

    let mut syms_by_file: HashMap<i64, Vec<&SymRow>> = HashMap::new();
    for sym in &symbols {
        syms_by_file.entry(sym.file_id).or_default().push(sym);
    }

    // Count across all loaded files how often each token appears (document frequency for rarity weight).
    let mut token_df: HashMap<&str, usize> = HashMap::new();
    for f in &files {
        for tok in &f.tokens {
            *token_df.entry(tok.as_str()).or_insert(0) += 1;
        }
    }

    let focus_set: HashSet<String> = focus_files
        .unwrap_or(&[])
        .iter()
        .map(|s| normalize_rel(s))
        .collect();
    let mut focus_tokens: HashSet<String> = HashSet::new();
    let mut focus_imports: Vec<String> = Vec::new();
    for f in &files {
        if focus_set.contains(&f.rel_path) {
            focus_tokens.extend(f.tokens.iter().cloned());
            focus_imports.extend(f.imports.iter().map(|imp| imp.to_ascii_lowercase()));
        }
    }
    let query_tokens: Vec<String> = focus_query
        .map(split_identifier_tokens)
        .unwrap_or_default();

    let total_docs = files.len().max(1) as f64;
    let mut scored: Vec<(&FileRow, f64, usize)> = files
        .iter()
        .map(|file| {
            let file_syms = syms_by_file.get(&file.id).map_or(&[][..], Vec::as_slice);
            let mut inbound_score = 0.0f64;
            let mut exported_count = 0usize;
            for sym in file_syms {
                if sym.exported && sym.parent_name.is_none() {
                    exported_count += 1;
                }
                if sym.name.len() < 3 {
                    continue;
                }
                let df = token_df.get(sym.name.as_str()).copied().unwrap_or(0);
                // Subtract 1 for self-mention in defining file.
                let external_refs = df.saturating_sub(1);
                if external_refs > 0 {
                    let rarity = ((total_docs + 1.0) / (df as f64 + 1.0)).ln().clamp(0.4, 4.0);
                    let weight = if sym.exported { 1.5 } else { 0.6 };
                    inbound_score += (external_refs.min(12) as f64) * rarity * weight;
                }
            }

            let mut score = inbound_score
                + (exported_count.min(20) as f64) * 1.1
                + ((file.line_count as f64).ln_1p() * 0.35);

            if is_test_path(&file.rel_path) {
                score *= 0.35;
            }
            if focus_set.contains(&file.rel_path) {
                score += 200.0;
            } else if !focus_tokens.is_empty() || !focus_imports.is_empty() {
                let shared = file_syms
                    .iter()
                    .filter(|s| focus_tokens.contains(&s.name))
                    .count();
                score += (shared as f64) * 25.0;
                let stem = Path::new(&file.rel_path)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .map(str::to_ascii_lowercase)
                    .unwrap_or_default();
                if stem.len() >= 3 && focus_imports.iter().any(|imp| imp.contains(&stem)) {
                    score += 35.0;
                }
            }
            if !query_tokens.is_empty() {
                let path_lower = file.rel_path.to_ascii_lowercase();
                for qt in &query_tokens {
                    if qt.len() < 2 {
                        continue;
                    }
                    if path_lower.contains(qt) {
                        score += 18.0;
                    }
                    if file_syms
                        .iter()
                        .any(|s| s.name.to_ascii_lowercase().contains(qt))
                    {
                        score += 12.0;
                    }
                }
            }
            (file, score, exported_count)
        })
        .collect();

    scored.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.rel_path.cmp(&b.0.rel_path))
    });

    let selected: Vec<(&FileRow, f64)> = scored
        .into_iter()
        .take(max_files)
        .map(|(f, s, _)| (f, s))
        .collect();

    // Group selected files by parent directory for a scannable tree layout.
    let mut by_dir: BTreeMap<String, Vec<(&FileRow, f64)>> = BTreeMap::new();
    for (f, s) in selected {
        let dir = Path::new(&f.rel_path)
            .parent()
            .and_then(|p| p.to_str())
            .filter(|d| !d.is_empty())
            .unwrap_or(".")
            .to_owned();
        by_dir.entry(dir).or_default().push((f, s));
    }

    let mut map_text = String::new();
    let mut shown_files = 0usize;
    let footer_reserve = 120usize;
    let budget = max_bytes.saturating_sub(footer_reserve).max(400);

    'outer: for (dir, mut entries) in by_dir {
        entries.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.rel_path.cmp(&b.0.rel_path))
        });
        let header = format!("{dir}/\n");
        if map_text.len() + header.len() > budget {
            break;
        }
        map_text.push_str(&header);
        for (file, _) in entries {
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
    top.sort_by(|a, b| {
        b.exported
            .cmp(&a.exported)
            .then_with(|| kind_priority(&b.kind).cmp(&kind_priority(&a.kind)))
            .then_with(|| a.start_line.cmp(&b.start_line))
    });
    let total = top.len();
    let mut parts: Vec<String> = top
        .into_iter()
        .take(max_syms)
        .map(|s| {
            let vis = if s.exported { "pub " } else { "" };
            let short_kind = short_kind_label(&s.kind);
            format!("{vis}{short_kind} {} (L{}-{})", s.name, s.start_line, s.end_line)
        })
        .collect();
    if total > max_syms {
        parts.push(format!("+{} more", total - max_syms));
    }
    parts.join(", ")
}

fn kind_priority(kind: &str) -> u8 {
    match kind {
        "struct" | "class" | "interface" | "trait" | "enum" => 4,
        "function" | "method" => 3,
        "type" | "module" => 2,
        _ => 1,
    }
}

fn short_kind_label(kind: &str) -> &str {
    match kind {
        "function" => "fn",
        "method" => "fn",
        "interface" => "iface",
        "constant" => "const",
        "module" => "mod",
        other => other,
    }
}

/// Cross-repository symbol search using FTS5 + exact/prefix/substring ranking.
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
    if q.is_empty() {
        bail!("`query` is required for repo_index action='symbols'");
    }
    let q_lower = q.to_ascii_lowercase();
    let lang_set = normalize_lang_filter(languages);
    let prefix_norm = path_prefix.map(normalize_rel);

    let mut candidates: HashMap<i64, (f64, Value)> = HashMap::new();

    // 1. Direct SQL name match (exact, prefix, substring — catches symbols with punctuation/underscores cleanly)
    let like_pat = format!("%{}%", q_lower.replace('%', "\\%").replace('_', "\\_"));
    {
        let mut stmt = conn.prepare(
            "SELECT s.id, f.rel_path, f.lang, s.name, s.parent_name, s.kind, s.signature,
                    s.start_line, s.end_line, s.exported
             FROM symbols s
             JOIN files f ON f.id = s.file_id
             WHERE lower(s.name) LIKE ?1 ESCAPE '\\'
             LIMIT 300",
        )?;
        let rows = stmt.query_map(params![&like_pat], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, u32>(7)?,
                row.get::<_, u32>(8)?,
                row.get::<_, i64>(9)? != 0,
            ))
        })?;
        for row in rows {
            let (id, rel_path, lang, name, parent, sym_kind, sig, start, end, exported) = row?;
            if !matches_filters(&rel_path, &lang, &sym_kind, exported, kind, exported_only, prefix_norm.as_deref(), lang_set.as_ref()) {
                continue;
            }
            let score = score_symbol_match(&name, &q_lower, q, exported, 0.0);
            candidates.insert(
                id,
                (
                    score,
                    json!({
                        "file": rel_path,
                        "language": lang,
                        "name": name,
                        "parent": parent,
                        "kind": sym_kind,
                        "start_line": start,
                        "end_line": end,
                        "signature": clip_line(&sig, 140),
                        "exported": exported,
                    }),
                ),
            );
        }
    }

    // 2. FTS5 search over split camelCase/snake_case tokens, signature, and path
    let fts_tokens = split_identifier_tokens(q);
    if !fts_tokens.is_empty() {
        let fts_expr = fts_tokens
            .iter()
            .filter(|t| !t.is_empty())
            .map(|t| format!("\"{}\"*", t.replace('"', "")))
            .collect::<Vec<_>>()
            .join(" AND ");
        if !fts_expr.is_empty()
            && let Ok(mut stmt) = conn.prepare(
                "SELECT s.id, f.rel_path, f.lang, s.name, s.parent_name, s.kind, s.signature,
                        s.start_line, s.end_line, s.exported, bm25(symbols_search)
                 FROM symbols_search
                 JOIN symbols s ON s.id = symbols_search.symbol_id
                 JOIN files f ON f.id = s.file_id
                 WHERE symbols_search MATCH ?1
                 ORDER BY bm25(symbols_search)
                 LIMIT 200",
            )
            && let Ok(rows) = stmt.query_map(params![&fts_expr], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, u32>(7)?,
                    row.get::<_, u32>(8)?,
                    row.get::<_, i64>(9)? != 0,
                    row.get::<_, f64>(10).unwrap_or(0.0),
                ))
            })
        {
            for row in rows.flatten() {
                let (id, rel_path, lang, name, parent, sym_kind, sig, start, end, exported, bm25) = row;
                if !matches_filters(&rel_path, &lang, &sym_kind, exported, kind, exported_only, prefix_norm.as_deref(), lang_set.as_ref()) {
                    continue;
                }
                let fts_bonus = (-bm25).clamp(0.0, 25.0);
                let score = score_symbol_match(&name, &q_lower, q, exported, fts_bonus);
                candidates
                    .entry(id)
                    .and_modify(|(prev, _)| {
                        if score > *prev {
                            *prev = score;
                        }
                    })
                    .or_insert_with(|| {
                        (
                            score,
                            json!({
                                "file": rel_path,
                                "language": lang,
                                "name": name,
                                "parent": parent,
                                "kind": sym_kind,
                                "start_line": start,
                                "end_line": end,
                                "signature": clip_line(&sig, 140),
                                "exported": exported,
                            }),
                        )
                    });
            }
        }
    }

    let mut ranked: Vec<(f64, Value)> = candidates.into_values().collect();
    ranked.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                a.1["file"]
                    .as_str()
                    .cmp(&b.1["file"].as_str())
                    .then_with(|| a.1["start_line"].as_u64().cmp(&b.1["start_line"].as_u64()))
            })
    });
    let total_matched = ranked.len();
    let budget = max_bytes.saturating_sub(256).max(512);
    let mut used_bytes = 0usize;
    let mut items = Vec::new();
    for (_, v) in ranked.into_iter().take(limit) {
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

fn score_symbol_match(
    name: &str,
    q_lower: &str,
    q_exact: &str,
    exported: bool,
    fts_bonus: f64,
) -> f64 {
    let name_lower = name.to_ascii_lowercase();
    let mut score = fts_bonus;
    if name == q_exact {
        score += 120.0;
    } else if name_lower == q_lower {
        score += 95.0;
    } else if name_lower.starts_with(q_lower) {
        score += 65.0;
    } else if name_lower.contains(q_lower) {
        score += 40.0;
    }
    if exported {
        score += 15.0;
    }
    score
}

/// Zero-embedding Lexical IDF file & passage ranking (inspired by OMP `jfind/lexical.ts` + `passages.ts`).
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
    let keywords = derive_keywords(query, raw_keywords);
    if keywords.is_empty() {
        bail!("provide `query` or `keywords` for repo_index action='rank'");
    }
    let query_mentions_test = keywords.iter().any(|k| k.contains("test") || k.contains("spec"));

    let files = load_filtered_files(conn, path_prefix, languages)?;
    let files_scanned = files.len();

    struct FileHit {
        file_id: i64,
        rel_path: String,
        lang: String,
        counts: Vec<usize>,
        matched_lines: Vec<(usize, Vec<usize>)>, // (1-based line_no, matched keyword indices)
    }

    let raw_hits: Vec<FileHit> = files
        .par_iter()
        .filter_map(|file| {
            let abs = canonical_root.join(&file.rel_path);
            let text = fs::read_to_string(&abs).ok()?;
            let mut counts = vec![0usize; keywords.len()];
            let mut matched_lines = Vec::new();
            let path_lower = file.rel_path.to_ascii_lowercase();
            for (k_idx, kw) in keywords.iter().enumerate() {
                if path_lower.contains(kw.as_str()) {
                    counts[k_idx] += 2;
                }
            }
            for (idx, line) in text.lines().enumerate() {
                let lower = line.to_ascii_lowercase();
                let mut line_kws = Vec::new();
                for (k_idx, kw) in keywords.iter().enumerate() {
                    let occ = lower.matches(kw.as_str()).count();
                    if occ > 0 {
                        counts[k_idx] += occ;
                        line_kws.push(k_idx);
                    }
                }
                if !line_kws.is_empty() {
                    matched_lines.push((idx + 1, line_kws));
                }
            }
            if counts.iter().all(|&c| c == 0) {
                return None;
            }
            Some(FileHit {
                file_id: file.id,
                rel_path: file.rel_path.clone(),
                lang: file.lang.clone(),
                counts,
                matched_lines,
            })
        })
        .collect();

    // Document frequency per keyword and OMP jfind clamped IDF in [0.5, 6.0].
    let mut df = vec![0usize; keywords.len()];
    for hit in &raw_hits {
        for (k_idx, &c) in hit.counts.iter().enumerate() {
            if c > 0 {
                df[k_idx] += 1;
            }
        }
    }
    let n_docs = files_scanned.max(1) as f64;
    let idf: Vec<f64> = df
        .iter()
        .map(|&d| ((n_docs + 1.0) / (d as f64 + 1.0)).ln().clamp(0.5, 6.0))
        .collect();

    let mut scored_hits: Vec<(f64, FileHit)> = raw_hits
        .into_iter()
        .map(|hit| {
            let mut sum = 0.0f64;
            let mut distinct = 0usize;
            for (k_idx, &c) in hit.counts.iter().enumerate() {
                if c > 0 {
                    distinct += 1;
                    // Log-damped TF so one giant repeated constant doesn't swamp multi-concept files.
                    sum += idf[k_idx] * (1.0 + (c as f64).ln());
                }
            }
            let coverage_mult = 1.0 + (distinct as f64 / keywords.len() as f64) * 1.5;
            let mut score = sum * coverage_mult;
            if !query_mentions_test && is_test_path(&hit.rel_path) {
                score *= 0.55;
            }
            (score, hit)
        })
        .collect();

    scored_hits.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.1.rel_path.cmp(&b.1.rel_path))
    });
    let total_hits = scored_hits.len();
    scored_hits.truncate(limit);

    // Load symbols for the top hit files to annotate each passage window with its enclosing AST symbol,
    // staying strictly within `max_bytes` so MCP callers receive structured JSON without disk spill.
    let budget = max_bytes.saturating_sub(256).max(512);
    let mut used_bytes = 0usize;
    let mut hit_results = Vec::with_capacity(scored_hits.len());
    for (score, hit) in scored_hits {
        let syms = load_symbols_for_file_id(conn, hit.file_id)?;
        let abs = canonical_root.join(&hit.rel_path);
        let source = fs::read_to_string(&abs).unwrap_or_default();
        let all_lines: Vec<&str> = source.lines().collect();
        let windows = build_passage_windows(&all_lines, &hit.matched_lines, &idf, &syms, 2);
        let matched_keywords: Vec<&str> = keywords
            .iter()
            .enumerate()
            .filter(|(idx, _)| hit.counts[*idx] > 0)
            .map(|(_, kw)| kw.as_str())
            .collect();
        let rounded_score = (score * 100.0).round() / 100.0;
        let build_hit = |wins: Vec<Value>| -> Value {
            json!({
                "file": hit.rel_path,
                "language": hit.lang,
                "score": rounded_score,
                "matched_keywords": matched_keywords,
                "windows": wins,
            })
        };

        let full_hit = build_hit(windows.clone());
        let full_bytes = serde_json::to_string(&full_hit)
            .map(|s| s.len() + 1)
            .unwrap_or(0);
        if used_bytes + full_bytes <= budget {
            used_bytes += full_bytes;
            hit_results.push(full_hit);
            continue;
        }

        if windows.len() > 1 {
            let one_win = build_hit(windows.into_iter().take(1).collect());
            let one_bytes = serde_json::to_string(&one_win)
                .map(|s| s.len() + 1)
                .unwrap_or(0);
            if used_bytes + one_bytes <= budget {
                used_bytes += one_bytes;
                hit_results.push(one_win);
                continue;
            }
            if hit_results.is_empty() {
                let fallback = if one_bytes <= budget {
                    one_win
                } else {
                    build_hit(Vec::new())
                };
                hit_results.push(fallback);
            }
            break;
        }

        if hit_results.is_empty() {
            hit_results.push(build_hit(Vec::new()));
        }
        break;
    }

    Ok(json!({
        "keywords": keywords,
        "files_scanned": files_scanned,
        "total_hits": total_hits,
        "count": hit_results.len(),
        "hits": hit_results,
    }))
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
    // Cluster nearby matching lines (within 4 lines, max 8-line span) into contiguous spans.
    let mut clusters: Vec<(usize, usize, f64)> = Vec::new();
    for (line_no, kw_idxs) in matched_lines {
        let line_weight: f64 = kw_idxs.iter().map(|&k| idf.get(k).copied().unwrap_or(1.0)).sum();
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

    // Definitions from symbols table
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

    // Fast pre-filter using token_set when len >= 3, otherwise scan all filtered files.
    let candidate_files: Vec<&FileRow> = files
        .iter()
        .filter(|f| sym.len() < 3 || f.tokens.contains(sym) || f.tokens.len() >= 500)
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

    // Non-test files first, then deterministic path + line order.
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

fn load_filtered_files(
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

fn load_symbols_for_file_id(conn: &Connection, file_id: i64) -> Result<Vec<SymRow>> {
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

fn find_enclosing_symbol(syms: &[SymRow], line_no: u32) -> Option<String> {
    syms.iter()
        .filter(|s| s.start_line <= line_no && line_no <= s.end_line)
        .min_by_key(|s| s.end_line.saturating_sub(s.start_line))
        .map(|s| match &s.parent_name {
            Some(parent) => format!("{parent}::{}", s.name),
            None => s.name.clone(),
        })
}

fn derive_keywords(query: Option<&str>, raw_keywords: Option<&[String]>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    if let Some(kws) = raw_keywords {
        for raw in kws {
            let trimmed = raw.trim().to_ascii_lowercase();
            if trimmed.len() >= 2 && seen.insert(trimmed.clone()) {
                out.push(trimmed);
            }
        }
    }
    if let Some(q) = query {
        // Keep exact whitespace words (preserving identifiers like `ReadLedger` or `foo_bar`)
        // AND split camelCase/snake_case sub-tokens.
        for word in q.split_whitespace() {
            let clean = word
                .trim_matches(|c: char| !c.is_alphanumeric() && c != '_')
                .to_ascii_lowercase();
            if clean.chars().count() >= 2 && seen.insert(clean.clone()) {
                out.push(clean);
            }
        }
        for tok in split_identifier_tokens(q) {
            if tok.chars().count() >= 2 && seen.insert(tok.clone()) {
                out.push(tok);
            }
        }
    }
    out.truncate(24);
    out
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

fn normalize_rel(raw: &str) -> String {
    raw.trim()
        .replace('\\', "/")
        .trim_start_matches("./")
        .trim_end_matches('/')
        .to_owned()
}

fn is_test_path(rel_path: &str) -> bool {
    let lower = rel_path.to_ascii_lowercase();
    lower.starts_with("tests/")
        || lower.starts_with("test/")
        || lower.contains("/tests/")
        || lower.contains("/__tests__/")
        || lower.contains(".test.")
        || lower.contains(".spec.")
        || lower.ends_with("_test.go")
        || lower.ends_with("_test.rs")
}

fn clip_line(line: &str, max_bytes: usize) -> String {
    if line.len() <= max_bytes {
        return line.to_owned();
    }
    let cut = line.floor_char_boundary(max_bytes);
    format!("{}…", &line[..cut])
}
