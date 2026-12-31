//! Deterministic change impact analysis (`repo_index(action="blast_radius")`).
//!
//! Combines in-process VCS diff parsing (`omp-vcs`), AST symbol span mapping (`symbols`),
//! parallel static cross-file reference & import scanning, test-file classification, and
//! file-bound `memory` pitfall/convention lookup within a strict inline byte budget.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs,
    path::Path,
};

use anyhow::Result;
use omp_vcs::DiffOptions;
use rayon::prelude::*;
use regex::Regex;
use rusqlite::{Connection, params};
use serde_json::{Value, json};

use crate::path_guard::{display_relative, resolve_in_root};

use super::{
    extract::MAX_TOKENS_PER_FILE,
    rank::{
        GENERIC_FILE_STEMS, SymRow, clip_line, find_enclosing_symbol, is_test_path, kind_priority,
        load_filtered_files, load_symbols_for_file_id, normalize_rel,
    },
};

const MAX_CHANGED_SYMBOLS: usize = 15;
const MAX_HITS_PER_FILE: usize = 8;

const GENERIC_SYMBOL_NAMES: &[&str] = &[
    "new", "default", "fmt", "from", "into", "run", "get", "set", "id", "len", "is_empty",
    "clone", "drop", "main", "test", "tests", "mod", "init", "build", "parse", "read", "write",
    "open", "close", "load", "save", "next", "push", "pop", "clear", "reset", "status", "error",
];

#[derive(Debug, Clone)]
struct ChangedSymbol {
    file: String,
    name: String,
    parent_name: Option<String>,
    kind: String,
    start_line: u32,
    end_line: u32,
    exported: bool,
}

#[derive(Debug, Clone)]
struct RawCallerHit {
    line: usize,
    symbol: String,
    preview: String,
}

#[derive(Debug, Clone)]
struct FileImpact {
    file_id: i64,
    rel_path: String,
    is_test: bool,
    imported_match: bool,
    matched_symbols: BTreeSet<String>,
    hits: Vec<RawCallerHit>,
}

type ChangedSpans = BTreeMap<String, Option<Vec<(u32, u32)>>>;

/// Analyze the deterministic blast radius of uncommitted VCS changes, a specified `base_ref`,
/// or an explicit list of `focus_files`.
#[allow(clippy::too_many_arguments)]
pub fn analyze_blast_radius(
    conn: &Connection,
    canonical_root: &Path,
    base_ref: Option<&str>,
    focus_files: Option<&[String]>,
    path_prefix: Option<&str>,
    languages: Option<&[String]>,
    limit: usize,
    max_bytes: usize,
) -> Result<Value> {
    let base_trimmed = base_ref.map(str::trim).filter(|s| !s.is_empty());
    let (source_label, changed_spans): (String, ChangedSpans) =
        if let Some(focus) = focus_files.filter(|f| !f.is_empty()) {
            let mut map = BTreeMap::new();
            for raw in focus {
                let rel = resolve_in_root(canonical_root, Path::new(raw))
                    .map(|abs| display_relative(canonical_root, &abs))
                    .unwrap_or_else(|_| normalize_rel(raw));
                if !rel.is_empty() && rel != "." {
                    map.insert(rel, None);
                }
            }
            ("focus_files".to_owned(), map)
        } else {
            let Some(repo) = omp_vcs::detect(canonical_root)? else {
                return Ok(json!({
                    "action": "blast_radius",
                    "source": "none",
                    "changed_files": [],
                    "changed_symbols": [],
                    "impacted_callers": [],
                    "affected_tests": [],
                    "related_memories": [],
                    "note": "not a Git/Jujutsu repository; pass focus_files=[...] to analyze specific files",
                }));
            };
            let (label, diff_res) = match base_trimmed {
                None => ("uncommitted".to_owned(), repo.uncommitted_diff(&[])),
                Some("staged") | Some("--cached") => (
                    "staged".to_owned(),
                    repo.diff_text(&DiffOptions {
                        cached: true,
                        ..DiffOptions::default()
                    }),
                ),
                Some(rev) => (
                    format!("base:{rev}"),
                    repo.diff_text(&DiffOptions {
                        base: Some(rev.to_owned()),
                        ..DiffOptions::default()
                    }),
                ),
            };
            let diff_text = diff_res?;
            let parsed = parse_unified_diff_hunks(&diff_text);
            let mapped = parsed
                .into_iter()
                .map(|(path, spans)| {
                    let opt = (!spans.is_empty()).then_some(spans);
                    (path, opt)
                })
                .collect();
            (label, mapped)
        };

    if changed_spans.is_empty() {
        return Ok(json!({
            "action": "blast_radius",
            "source": source_label,
            "changed_files": [],
            "changed_symbols": [],
            "impacted_callers": [],
            "affected_tests": [],
            "related_memories": [],
            "note": "no uncommitted changes detected; pass focus_files=[...] or query=\"HEAD~1\" to inspect a specific scope",
        }));
    }

    let changed_files: Vec<String> = changed_spans.keys().cloned().collect();
    let changed_set: HashSet<String> = changed_files.iter().cloned().collect();

    // Map changed files & hunk line ranges to AST symbols from the repo index.
    let mut changed_symbols: Vec<ChangedSymbol> = Vec::new();
    let mut file_id_stmt = conn.prepare("SELECT id FROM files WHERE rel_path = ?1")?;
    for (rel_path, spans_opt) in &changed_spans {
        let Ok(file_id) = file_id_stmt.query_row(params![rel_path], |r| r.get::<_, i64>(0)) else {
            continue;
        };
        let syms = load_symbols_for_file_id(conn, file_id)?;
        let selected: Vec<&SymRow> = match spans_opt {
            Some(spans) => {
                let overlapped: Vec<&SymRow> = syms
                    .iter()
                    .filter(|s| {
                        spans
                            .iter()
                            .any(|&(lo, hi)| s.start_line <= hi && s.end_line >= lo)
                    })
                    .collect();
                if !overlapped.is_empty() {
                    overlapped
                } else {
                    syms.iter().filter(|s| s.exported).take(5).collect()
                }
            }
            None => {
                let exported: Vec<&SymRow> = syms.iter().filter(|s| s.exported).collect();
                if !exported.is_empty() {
                    exported
                } else {
                    syms.iter().take(10).collect()
                }
            }
        };
        for s in selected {
            changed_symbols.push(ChangedSymbol {
                file: rel_path.clone(),
                name: s.name.clone(),
                parent_name: s.parent_name.clone(),
                kind: s.kind.clone(),
                start_line: s.start_line,
                end_line: s.end_line,
                exported: s.exported,
            });
        }
    }

    changed_symbols.sort_by(|a, b| {
        b.exported
            .cmp(&a.exported)
            .then_with(|| kind_priority(&a.kind).cmp(&kind_priority(&b.kind)))
            .then_with(|| a.file.cmp(&b.file))
            .then_with(|| a.start_line.cmp(&b.start_line))
    });
    let mut seen_sym_key = HashSet::new();
    changed_symbols.retain(|s| {
        seen_sym_key.insert((
            s.file.clone(),
            s.name.clone(),
            s.parent_name.clone(),
            s.start_line,
        ))
    });
    changed_symbols.truncate(MAX_CHANGED_SYMBOLS);

    // Select high-signal symbol names to scan externally.
    let mut specific_names: Vec<String> = Vec::new();
    let mut fallback_names: Vec<String> = Vec::new();
    let mut seen_names = HashSet::new();
    for s in &changed_symbols {
        if !seen_names.insert(s.name.clone()) {
            continue;
        }
        let lower = s.name.to_ascii_lowercase();
        if s.name.len() >= 3 && !GENERIC_SYMBOL_NAMES.contains(&lower.as_str()) {
            specific_names.push(s.name.clone());
        } else if s.name.len() >= 2 {
            fallback_names.push(s.name.clone());
        }
    }
    let search_names: Vec<String> = if !specific_names.is_empty() {
        specific_names
    } else {
        fallback_names.into_iter().take(3).collect()
    };

    let compiled_regexes: Vec<(String, Regex)> = search_names
        .iter()
        .filter_map(|name| {
            let escaped = regex::escape(name);
            Regex::new(&format!(r"\b{escaped}\b"))
                .ok()
                .map(|re| (name.clone(), re))
        })
        .collect();

    // Build import-matching tokens for changed files (non-generic stems & module paths).
    let changed_stems: HashSet<String> = changed_files
        .iter()
        .filter_map(|rel| {
            let stem = Path::new(rel)
                .file_stem()
                .and_then(|s| s.to_str())?
                .to_ascii_lowercase();
            (stem.len() >= 3 && !GENERIC_FILE_STEMS.contains(&stem.as_str())).then_some(stem)
        })
        .collect();

    let all_files = load_filtered_files(conn, path_prefix, languages)?;
    let impacts: Vec<FileImpact> = all_files
        .par_iter()
        .filter(|file| !changed_set.contains(&file.rel_path))
        .filter_map(|file| {
            let imported_match = file.imports.iter().any(|imp| {
                let imp_lower = imp.to_ascii_lowercase();
                changed_stems.iter().any(|stem| {
                    imp_lower == *stem
                        || imp_lower.ends_with(&format!("/{stem}"))
                        || imp_lower.ends_with(&format!("::{stem}"))
                        || imp_lower.ends_with(&format!(".{stem}"))
                })
            });

            let candidate_res: Vec<&(String, Regex)> = compiled_regexes
                .iter()
                .filter(|(name, _)| {
                    file.tokens.contains(name.as_str()) || file.tokens.len() >= MAX_TOKENS_PER_FILE
                })
                .collect();

            let mut matched_symbols = BTreeSet::new();
            let mut hits = Vec::new();
            if !candidate_res.is_empty()
                && let Ok(source) = fs::read_to_string(canonical_root.join(&file.rel_path))
            {
                for (idx, line) in source.lines().enumerate() {
                    for (sym_name, re) in &candidate_res {
                        if re.is_match(line) {
                            matched_symbols.insert((*sym_name).clone());
                            if hits.len() < MAX_HITS_PER_FILE {
                                hits.push(RawCallerHit {
                                    line: idx + 1,
                                    symbol: (*sym_name).clone(),
                                    preview: clip_line(line.trim(), 120),
                                });
                            }
                            break;
                        }
                    }
                    if hits.len() >= MAX_HITS_PER_FILE
                        && matched_symbols.len() >= candidate_res.len()
                    {
                        break;
                    }
                }
            }

            if !imported_match && hits.is_empty() {
                return None;
            }
            Some(FileImpact {
                file_id: file.id,
                rel_path: file.rel_path.clone(),
                is_test: is_test_path(&file.rel_path),
                imported_match,
                matched_symbols,
                hits,
            })
        })
        .collect();

    let (mut tests, mut callers): (Vec<FileImpact>, Vec<FileImpact>) =
        impacts.into_iter().partition(|imp| imp.is_test);

    let impact_cmp = |a: &FileImpact, b: &FileImpact| {
        b.hits
            .len()
            .cmp(&a.hits.len())
            .then_with(|| b.matched_symbols.len().cmp(&a.matched_symbols.len()))
            .then_with(|| b.imported_match.cmp(&a.imported_match))
            .then_with(|| a.rel_path.cmp(&b.rel_path))
    };
    callers.sort_by(impact_cmp);
    tests.sort_by(impact_cmp);

    let total_impacted_callers = callers.len();
    let total_affected_tests = tests.len();
    callers.truncate(limit);
    tests.truncate(limit.min(15));

    // Attach enclosing symbols for winning callers within byte budget.
    let budget = max_bytes.saturating_sub(512).max(1_024);
    let mut used_bytes = 0usize;
    let mut sym_cache: HashMap<i64, Vec<SymRow>> = HashMap::new();

    let changed_symbols_json: Vec<Value> = changed_symbols
        .iter()
        .map(|s| {
            let qualified = match &s.parent_name {
                Some(p) => format!("{p}::{}", s.name),
                None => s.name.clone(),
            };
            json!({
                "file": s.file,
                "symbol": qualified,
                "kind": s.kind,
                "start_line": s.start_line,
                "end_line": s.end_line,
                "exported": s.exported,
            })
        })
        .collect();
    used_bytes += serde_json::to_string(&changed_symbols_json)
        .map(|s| s.len())
        .unwrap_or(0);

    let mut callers_json: Vec<Value> = Vec::with_capacity(callers.len());
    for imp in &callers {
        let file_syms = sym_cache
            .entry(imp.file_id)
            .or_insert_with(|| load_symbols_for_file_id(conn, imp.file_id).unwrap_or_default());
        let sample_hits: Vec<Value> = imp
            .hits
            .iter()
            .take(3)
            .map(|h| {
                json!({
                    "line": h.line,
                    "symbol": h.symbol,
                    "enclosing": find_enclosing_symbol(file_syms, h.line as u32),
                    "text": h.preview,
                })
            })
            .collect();
        let entry = json!({
            "file": imp.rel_path,
            "hit_count": imp.hits.len(),
            "imported": imp.imported_match,
            "symbols": imp.matched_symbols.iter().cloned().collect::<Vec<_>>(),
            "hits": sample_hits,
        });
        let entry_bytes = serde_json::to_string(&entry).map(|s| s.len() + 1).unwrap_or(0);
        if used_bytes + entry_bytes > (budget * 3) / 4 && !callers_json.is_empty() {
            break;
        }
        used_bytes += entry_bytes;
        callers_json.push(entry);
    }

    let mut tests_json: Vec<Value> = Vec::with_capacity(tests.len());
    for imp in &tests {
        let entry = json!({
            "file": imp.rel_path,
            "hit_count": imp.hits.len(),
            "imported": imp.imported_match,
            "symbols": imp.matched_symbols.iter().cloned().collect::<Vec<_>>(),
        });
        let entry_bytes = serde_json::to_string(&entry).map(|s| s.len() + 1).unwrap_or(0);
        if used_bytes + entry_bytes > budget && !tests_json.is_empty() {
            break;
        }
        used_bytes += entry_bytes;
        tests_json.push(entry);
    }

    // Attach file-bound memories touching either changed files or top impacted callers.
    let mut mem_paths = changed_files.clone();
    for imp in callers.iter().take(10) {
        mem_paths.push(imp.rel_path.clone());
    }
    let related_memories: Vec<Value> =
        crate::memory::memories_for_files(canonical_root, &mem_paths, &[], 5)
            .into_iter()
            .map(|m| {
                json!({
                    "id": m.id,
                    "kind": m.kind,
                    "title": m.title,
                    "snippet": m.snippet,
                    "stale": m.stale,
                })
            })
            .collect();

    let non_symbol_risks = detect_non_symbol_risks(&changed_files);

    // High-confidence co-edited siblings (weight >= 2.0) not already covered by callers/tests.
    let mut co_edit_exclude: HashSet<String> = changed_files.iter().cloned().collect();
    for imp in &callers {
        co_edit_exclude.insert(imp.rel_path.clone());
    }
    for imp in &tests {
        co_edit_exclude.insert(imp.rel_path.clone());
    }
    let co_edited_files: Vec<Value> =
        crate::experience::co_edited_neighbors(canonical_root, &changed_files, &co_edit_exclude, 5)
            .into_iter()
            .filter(|(f, _)| canonical_root.join(f).is_file())
            .map(|(file, weight)| json!({ "file": file, "weight": weight }))
            .collect();

    let mut out = json!({
        "action": "blast_radius",
        "source": source_label,
        "changed_files": changed_files,
        "changed_symbols": changed_symbols_json,
        "total_impacted_callers": total_impacted_callers,
        "impacted_callers": callers_json,
        "total_affected_tests": total_affected_tests,
        "affected_tests": tests_json,
        "related_memories": related_memories,
    });
    if !non_symbol_risks.is_empty() {
        out["non_symbol_risks"] = json!(non_symbol_risks);
    }
    if !co_edited_files.is_empty() {
        out["co_edited_files"] = json!(co_edited_files);
    }
    Ok(out)
}

/// Detect changed files that carry cross-cutting build, schema, CI, or plugin/hook contract
/// risk even though they do not define AST symbols tracked by callers.
pub(crate) fn detect_non_symbol_risks(changed_files: &[String]) -> Vec<Value> {
    let mut risks = Vec::new();
    for raw in changed_files {
        let norm = raw.replace('\\', "/");
        let trimmed = norm.trim_start_matches("./");
        let lower = trimmed.to_ascii_lowercase();
        let file_name = Path::new(&lower)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");

        let hit: Option<(&'static str, &'static str)> = match file_name {
            "cargo.toml"
            | "cargo.lock"
            | "package.json"
            | "pnpm-lock.yaml"
            | "package-lock.json"
            | "yarn.lock"
            | "go.mod"
            | "go.sum"
            | "pyproject.toml"
            | "uv.lock"
            | "requirements.txt" => Some((
                "manifest_lock",
                "Dependency/build manifest change can affect workspace crates or resolution",
            )),
            "hooks.json" | "plugin.json" | "mcp_config.json" => Some((
                "plugin_hook_config",
                "Plugin/MCP/hook registration change affects client lifecycle or tool loading",
            )),
            "openapi.yaml" | "openapi.yml" | "openapi.json" | "swagger.json" => Some((
                "schema_contract",
                "API contract specification change may break external clients or generators",
            )),
            _ if file_name == "dockerfile"
                || file_name.starts_with("dockerfile.")
                || ((file_name.starts_with("docker-compose") || file_name.starts_with("compose"))
                    && (file_name.ends_with(".yml") || file_name.ends_with(".yaml")))
                || lower.starts_with(".github/workflows/") =>
            {
                Some((
                    "ci_runtime",
                    "CI or container runtime config change affects build/test/deploy behavior",
                ))
            }
            _ if lower.ends_with(".proto")
                || lower.ends_with(".graphql")
                || lower.ends_with(".gql")
                || lower.ends_with(".sql")
                || lower.starts_with("migrations/")
                || lower.contains("/migrations/")
                || lower.ends_with(".schema.json")
                || (file_name.contains("schema") && file_name.ends_with(".json")) =>
            {
                Some((
                    "schema_contract",
                    "Schema/migration/IDL change impacts persistence or wire compatibility",
                ))
            }
            _ => None,
        };

        if let Some((category, reason)) = hit {
            risks.push(json!({
                "file": trimmed,
                "category": category,
                "reason": reason,
            }));
        }
    }
    risks
}

/// Parse unified diff (`+++ b/<path>`, `@@ -a,b +c,d @@`, and `+`/`-` body lines) into
/// merged 1-based modified line spans per file, ignoring unchanged `-U3` context lines.
pub(crate) fn parse_unified_diff_hunks(diff: &str) -> BTreeMap<String, Vec<(u32, u32)>> {
    let mut raw_lines_by_file: BTreeMap<String, Vec<u32>> = BTreeMap::new();
    let mut current_file: Option<String> = None;
    let mut cur_new_line: Option<u32> = None;

    for raw_line in diff.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if let Some(rest) = line.strip_prefix("+++ ") {
            let path_part = rest.split('\t').next().unwrap_or(rest).trim();
            let unquoted = path_part
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .unwrap_or(path_part);
            if unquoted == "/dev/null" || unquoted.is_empty() {
                current_file = None;
                cur_new_line = None;
                continue;
            }
            let stripped = unquoted.strip_prefix("b/").unwrap_or(unquoted);
            let norm = normalize_rel(stripped);
            if !norm.is_empty() {
                raw_lines_by_file.entry(norm.clone()).or_default();
                current_file = Some(norm);
            } else {
                current_file = None;
            }
            cur_new_line = None;
            continue;
        }
        if line.starts_with("diff --git ") || line.starts_with("--- ") {
            cur_new_line = None;
            continue;
        }
        if let Some(file) = current_file.as_ref() {
            if let Some(hunk) = line.strip_prefix("@@ ") {
                cur_new_line = parse_new_hunk_start(hunk);
                continue;
            }
            if let Some(new_line) = cur_new_line {
                if line.starts_with('+') {
                    raw_lines_by_file
                        .entry(file.clone())
                        .or_default()
                        .push(new_line.max(1));
                    cur_new_line = Some(new_line.saturating_add(1));
                } else if line.starts_with('-') {
                    raw_lines_by_file
                        .entry(file.clone())
                        .or_default()
                        .push(new_line.max(1));
                } else if line.starts_with(' ') || line.is_empty() {
                    cur_new_line = Some(new_line.saturating_add(1));
                } else if line.starts_with('\\') {
                    // "\ No newline at end of file" — does not advance line counter.
                }
            }
        }
    }

    raw_lines_by_file
        .into_iter()
        .map(|(file, mut lines)| {
            lines.sort_unstable();
            lines.dedup();
            let mut spans: Vec<(u32, u32)> = Vec::new();
            for ln in lines {
                if let Some(last) = spans.last_mut()
                    && ln <= last.1.saturating_add(1)
                {
                    last.1 = last.1.max(ln);
                } else {
                    spans.push((ln, ln));
                }
            }
            (file, spans)
        })
        .collect()
}

fn parse_new_hunk_start(hunk_rest: &str) -> Option<u32> {
    let plus_pos = hunk_rest.find('+')?;
    let after_plus = &hunk_rest[plus_pos + 1..];
    let range_tok = after_plus.split_whitespace().next()?;
    let start_str = match range_tok.split_once(',') {
        Some((s, _)) => s,
        None => range_tok,
    };
    start_str.parse::<u32>().ok()
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;
    use crate::{
        memory::{self, MEMORY_ENV_LOCK, MemoryInput},
        repo_index::{RepoIndexInput, execute},
    };

    #[test]
    fn parses_unified_diff_hunks_and_deletions() {
        let diff = "\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -10,3 +12,4 @@ fn foo()
 context_line
+added_one
+added_two
 context_after
@@ -30,3 +35,0 @@ fn bar()
-removed
";
        let hunks = parse_unified_diff_hunks(diff);
        assert_eq!(hunks.get("src/lib.rs"), Some(&vec![(13, 14), (35, 35)]));
    }

    #[test]
    fn blast_radius_maps_git_diff_to_callers_tests_and_memories() -> Result<()> {
        let _idx_guard = crate::repo_index::INDEX_ENV_LOCK.lock().unwrap();
        let _mem_guard = MEMORY_ENV_LOCK.lock().unwrap();
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path().join("demo");
        let idx_dir = tmp.path().join("indexes");
        let mem_db = tmp.path().join("mem.sqlite");
        fs::create_dir_all(repo.join("src"))?;
        fs::create_dir_all(repo.join("tests"))?;

        fs::write(
            repo.join("src/lib.rs"),
            "pub fn compute_score(x: i32) -> i32 {\n    x + 1\n}\n\npub fn untouched() -> i32 {\n    42\n}\n",
        )?;
        fs::write(
            repo.join("src/caller.rs"),
            "use crate::compute_score;\n\npub fn run_pipeline(v: i32) -> i32 {\n    compute_score(v)\n}\n",
        )?;
        fs::write(
            repo.join("tests/score_test.rs"),
            "#[test]\nfn checks_score() {\n    assert_eq!(compute_score(1), 2);\n}\n",
        )?;

        let run_git = |args: &[&str]| {
            let status = Command::new("git")
                .args(args)
                .current_dir(&repo)
                .env("GIT_AUTHOR_NAME", "Tester")
                .env("GIT_AUTHOR_EMAIL", "tester@example.com")
                .env("GIT_COMMITTER_NAME", "Tester")
                .env("GIT_COMMITTER_EMAIL", "tester@example.com")
                .status()
                .expect("run git");
            assert!(status.success(), "git {args:?} failed");
        };
        run_git(&["init", "-q"]);
        run_git(&["add", "."]);
        run_git(&["commit", "-q", "-m", "initial"]);

        let root = repo.canonicalize()?;
        unsafe {
            std::env::set_var("OMP_INDEX_DIR", &idx_dir);
            std::env::set_var("OMP_MEMORY_DB", &mem_db);
        }

        memory::execute(MemoryInput {
            action: "retain".into(),
            root: Some(root.clone()),
            title: Some("Score Overflow Pitfall".into()),
            content: Some("compute_score must avoid i32 overflow on edge inputs.".into()),
            kind: Some("pitfall".into()),
            files: Some(vec!["src/lib.rs".into()]),
            importance: Some(0.9),
            ..Default::default()
        })?;

        // Modify compute_score without committing.
        fs::write(
            repo.join("src/lib.rs"),
            "pub fn compute_score(x: i32) -> i32 {\n    x.saturating_add(2)\n}\n\npub fn untouched() -> i32 {\n    42\n}\n",
        )?;

        let res = execute(RepoIndexInput {
            root: root.clone(),
            action: "blast_radius".into(),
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

        assert_eq!(res["source"], "uncommitted");
        let syms = res["changed_symbols"].as_array().unwrap();
        assert!(
            syms.iter().any(|s| s["symbol"] == "compute_score"),
            "{res}"
        );
        assert!(
            !syms.iter().any(|s| s["symbol"] == "untouched"),
            "should only include hunk-overlapping symbols: {res}"
        );
        let callers = res["impacted_callers"].as_array().unwrap();
        assert!(
            callers.iter().any(|c| c["file"] == "src/caller.rs"),
            "{res}"
        );
        let tests = res["affected_tests"].as_array().unwrap();
        assert!(
            tests.iter().any(|t| t["file"] == "tests/score_test.rs"),
            "{res}"
        );
        let mems = res["related_memories"].as_array().unwrap();
        assert!(
            mems.iter().any(|m| m["title"] == "Score Overflow Pitfall"),
            "{res}"
        );

        // focus_files mode also works explicitly without relying on git diff.
        let non_git = tmp.path().join("plain");
        fs::create_dir_all(non_git.join("src"))?;
        fs::write(
            non_git.join("src/core.rs"),
            "pub fn special_helper() -> i32 { 7 }\n",
        )?;
        fs::write(
            non_git.join("src/use_core.rs"),
            "pub fn caller() -> i32 { special_helper() }\n",
        )?;
        let res_focus = execute(RepoIndexInput {
            root: non_git.canonicalize()?,
            action: "blast_radius".into(),
            path: None,
            query: None,
            keywords: None,
            kind: None,
            languages: None,
            exported_only: None,
            focus_files: Some(vec!["src/core.rs".into()]),
            focus_query: None,
            refresh: Some(true),
            limit: None,
            max_bytes: None,
        })?;
        assert_eq!(res_focus["source"], "focus_files");
        assert!(
            res_focus["impacted_callers"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["file"] == "src/use_core.rs"),
            "{res_focus}"
        );
        assert!(
            res.get("non_symbol_risks").is_none(),
            "normal Rust edits should omit non_symbol_risks: {res}"
        );

        unsafe {
            std::env::remove_var("OMP_INDEX_DIR");
            std::env::remove_var("OMP_MEMORY_DB");
        }
        Ok(())
    }

    #[test]
    fn detect_non_symbol_risks_flags_contract_files_and_skips_regular_code() {
        let normal = vec!["src/lib.rs".to_owned(), "tests/integration.rs".to_owned()];
        assert!(detect_non_symbol_risks(&normal).is_empty());

        let risky = vec![
            "Cargo.toml".to_owned(),
            "migrations/001_init.sql".to_owned(),
            ".github/workflows/ci.yml".to_owned(),
            "assets/hooks.json".to_owned(),
            "api/service.proto".to_owned(),
            "src/app.rs".to_owned(),
        ];
        let hits = detect_non_symbol_risks(&risky);
        assert_eq!(hits.len(), 5, "{hits:?}");
        assert_eq!(hits[0]["category"], "manifest_lock");
        assert_eq!(hits[1]["category"], "schema_contract");
        assert_eq!(hits[2]["category"], "ci_runtime");
        assert_eq!(hits[3]["category"], "plugin_hook_config");
        assert_eq!(hits[4]["category"], "schema_contract");
    }

    #[test]
    fn co_edit_priors_boost_search_and_surface_blast_co_edited_files() -> Result<()> {
        let _idx_guard = crate::repo_index::INDEX_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _mem_guard = MEMORY_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::experience::clear_in_memory_state();

        let tmp = tempfile::tempdir()?;
        let repo = tmp.path().join("coedit_demo");
        let idx_dir = tmp.path().join("indexes");
        let mem_db = tmp.path().join("mem.sqlite");
        fs::create_dir_all(repo.join("src"))?;
        fs::write(
            repo.join("src/alpha_calc.rs"),
            "pub fn compute_tax(amount: i32) -> i32 {\n    amount * 2\n}\n",
        )?;
        fs::write(
            repo.join("src/beta_calc.rs"),
            "pub fn compute_tax(amount: i32) -> i32 {\n    amount * 2\n}\n",
        )?;
        fs::write(
            repo.join("src/shared.rs"),
            "pub fn tax_rate() -> i32 {\n    5\n}\n",
        )?;
        let root = repo.canonicalize()?;

        unsafe {
            std::env::set_var("OMP_INDEX_DIR", &idx_dir);
            std::env::set_var("OMP_MEMORY_DB", &mem_db);
            std::env::remove_var("OMP_DISABLE_AUTO_EXPERIENCE");
        }

        // Before co-edits, alphabetical tie-breaking puts alpha_calc.rs first.
        let before = execute(RepoIndexInput {
            root: root.clone(),
            action: "search".into(),
            path: None,
            query: Some("compute_tax".into()),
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
        assert_eq!(before["hits"][0]["file"], "src/alpha_calc.rs", "{before}");

        // Record 2 co-edits on beta_calc.rs + shared.rs
        for _ in 0..2 {
            crate::experience::record_co_edits(
                &root,
                &["src/beta_calc.rs".into(), "src/shared.rs".into()],
            );
        }

        // Silent co-edit prior now boosts beta_calc.rs to rank #1.
        let after = execute(RepoIndexInput {
            root: root.clone(),
            action: "search".into(),
            path: None,
            query: Some("compute_tax".into()),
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
        assert_eq!(after["hits"][0]["file"], "src/beta_calc.rs", "{after}");

        // blast_radius on shared.rs surfaces beta_calc.rs under co_edited_files.
        let blast = execute(RepoIndexInput {
            root: root.clone(),
            action: "blast_radius".into(),
            path: None,
            query: None,
            keywords: None,
            kind: None,
            languages: None,
            exported_only: None,
            focus_files: Some(vec!["src/shared.rs".into()]),
            focus_query: None,
            refresh: Some(false),
            limit: None,
            max_bytes: None,
        })?;
        assert!(
            blast["co_edited_files"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["file"] == "src/beta_calc.rs"),
            "{blast}"
        );

        unsafe {
            std::env::remove_var("OMP_INDEX_DIR");
            std::env::remove_var("OMP_MEMORY_DB");
        }
        crate::experience::clear_in_memory_state();
        Ok(())
    }
}
