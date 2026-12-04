//! Fast parallel workspace walking, stat/blake3 incremental skipping,
//! Tree-sitter symbol extraction (via `omp-ast`), and import/token scanning.

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    time::{Instant, UNIX_EPOCH},
};

use anyhow::Result;
use ignore::WalkBuilder;
use omp_ast::{
    SupportLang,
    language::grammar::LanguageGrammar,
    ops::resolve_language,
    outline::{self, Item},
};
use rayon::prelude::*;
use regex::Regex;
use rusqlite::Connection;
use std::sync::LazyLock;

use crate::path_guard::display_relative;

use super::db::{
    ExtractedFile, ExtractedSymbol, StoredFileMeta, apply_sync_changes, load_existing_files,
};

const MAX_INDEX_FILE_BYTES: u64 = 512 * 1024;
const MAX_TOKENS_PER_FILE: usize = 500;
const MAX_IMPORTS_PER_FILE: usize = 64;

const PRUNED_DIRS: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    "node_modules",
    "target",
    "dist",
    "build",
    ".next",
    ".nuxt",
    ".venv",
    "venv",
    "__pycache__",
    ".cache",
    ".turbo",
    ".parcel-cache",
    "coverage",
    ".cocoindex_code",
    "vendor",
    "third_party",
    ".idea",
    ".vscode",
    "out",
    ".gradle",
];

const SKIP_BASENAMES: &[&str] = &[
    "Cargo.lock",
    "package-lock.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "bun.lock",
    "bun.lockb",
    "poetry.lock",
    "uv.lock",
    "composer.lock",
    "Gemfile.lock",
    "go.sum",
];

#[derive(Debug, Clone)]
pub struct SyncStats {
    pub total_files: usize,
    pub parsed_files: usize,
    pub stat_skipped: usize,
    pub hash_skipped: usize,
    pub removed_files: usize,
    pub total_symbols: usize,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone)]
struct DiscoveredFile {
    abs_path: PathBuf,
    rel_path: String,
    mtime_sec: i64,
    mtime_nsec: i64,
    byte_len: i64,
}

enum ParseOutcome {
    MtimeOnly(i64, i64, i64, i64),
    Parsed(ExtractedFile),
    Skip,
}

/// Incrementally synchronize the SQLite index for `canonical_root`.
pub fn sync_workspace(conn: &mut Connection, canonical_root: &Path) -> Result<SyncStats> {
    let started = Instant::now();
    let existing = load_existing_files(conn)?;
    let discovered = walk_eligible_files(canonical_root);

    let mut seen_paths = HashSet::with_capacity(discovered.len());
    let mut stat_skipped = 0usize;
    let mut candidates: Vec<(DiscoveredFile, Option<StoredFileMeta>)> = Vec::new();

    for file in discovered {
        seen_paths.insert(file.rel_path.clone());
        if let Some(prev) = existing.get(&file.rel_path) {
            if prev.mtime_sec == file.mtime_sec
                && prev.mtime_nsec == file.mtime_nsec
                && prev.byte_len == file.byte_len
            {
                stat_skipped += 1;
                continue;
            }
            candidates.push((file, Some(prev.clone())));
        } else {
            candidates.push((file, None));
        }
    }

    let removed_ids: Vec<i64> = existing
        .iter()
        .filter(|(rel, _)| !seen_paths.contains(*rel))
        .map(|(_, meta)| meta.id)
        .collect();

    let outcomes: Vec<ParseOutcome> = candidates
        .into_par_iter()
        .map(|(file, prev)| process_candidate(file, prev))
        .collect();

    let mut mtime_touches = Vec::new();
    let mut upserts = Vec::new();
    for outcome in outcomes {
        match outcome {
            ParseOutcome::MtimeOnly(id, sec, nsec, len) => {
                mtime_touches.push((id, sec, nsec, len));
            }
            ParseOutcome::Parsed(extracted) => upserts.push(extracted),
            ParseOutcome::Skip => {}
        }
    }

    let hash_skipped = mtime_touches.len();
    let parsed_files = upserts.len();
    let removed_files = removed_ids.len();

    apply_sync_changes(conn, &mtime_touches, &upserts, &removed_ids)?;

    let total_files: usize = conn
        .query_row("SELECT COUNT(*) FROM files", [], |r| r.get::<_, i64>(0))
        .unwrap_or(0) as usize;
    let total_symbols: usize = conn
        .query_row("SELECT COUNT(*) FROM symbols", [], |r| r.get::<_, i64>(0))
        .unwrap_or(0) as usize;

    Ok(SyncStats {
        total_files,
        parsed_files,
        stat_skipped,
        hash_skipped,
        removed_files,
        total_symbols,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

fn walk_eligible_files(canonical_root: &Path) -> Vec<DiscoveredFile> {
    let pruned: HashSet<&str> = PRUNED_DIRS.iter().copied().collect();
    let skipped_names: HashSet<&str> = SKIP_BASENAMES.iter().copied().collect();
    let mut builder = WalkBuilder::new(canonical_root);
    builder
        .hidden(true)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .parents(true)
        .follow_links(false)
        .filter_entry(move |entry| {
            if entry.depth() == 0 {
                return true;
            }
            let Some(name) = entry.file_name().to_str() else {
                return false;
            };
            if entry.file_type().is_some_and(|ft| ft.is_dir()) {
                return !pruned.contains(name);
            }
            !skipped_names.contains(name)
                && !name.ends_with(".min.js")
                && !name.ends_with(".min.css")
                && !name.ends_with(".map")
                && !name.ends_with(".wasm")
                && !name.ends_with(".sqlite")
                && !name.ends_with(".db")
        });

    let mut out = Vec::new();
    for entry in builder.build().flatten() {
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let path = entry.into_path();
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        if meta.len() == 0 || meta.len() > MAX_INDEX_FILE_BYTES {
            continue;
        }
        if !is_indexable_extension(&path) {
            continue;
        }
        let (mtime_sec, mtime_nsec) = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or((0, 0), |d| (d.as_secs() as i64, d.subsec_nanos() as i64));
        let rel_path = display_relative(canonical_root, &path);
        out.push(DiscoveredFile {
            abs_path: path,
            rel_path,
            mtime_sec,
            mtime_nsec,
            byte_len: meta.len() as i64,
        });
    }
    out
}

fn process_candidate(file: DiscoveredFile, prev: Option<StoredFileMeta>) -> ParseOutcome {
    let Ok(bytes) = fs::read(&file.abs_path) else {
        return ParseOutcome::Skip;
    };
    if bytes.iter().take(4096).any(|&b| b == 0) {
        return ParseOutcome::Skip;
    }
    let Ok(source) = String::from_utf8(bytes) else {
        return ParseOutcome::Skip;
    };
    let digest = blake3::hash(source.as_bytes()).to_hex();
    let hash16 = digest.as_str()[..16].to_owned();

    if let Some(prev_meta) = prev
        && prev_meta.blake3 == hash16
    {
        return ParseOutcome::MtimeOnly(
            prev_meta.id,
            file.mtime_sec,
            file.mtime_nsec,
            file.byte_len,
        );
    }

    let line_count = source.lines().count() as u32;
    let (lang_name, symbols) = extract_ast_symbols(&file.abs_path, &source);
    let imports = extract_imports(&source);
    let tokens = extract_identifier_tokens(&source);

    ParseOutcome::Parsed(ExtractedFile {
        rel_path: file.rel_path,
        lang: lang_name,
        mtime_sec: file.mtime_sec,
        mtime_nsec: file.mtime_nsec,
        byte_len: file.byte_len,
        blake3: hash16,
        line_count,
        imports,
        tokens,
        symbols,
    })
}

fn extract_ast_symbols(abs_path: &Path, source: &str) -> (String, Vec<ExtractedSymbol>) {
    let Ok(lang) = resolve_language(None, abs_path) else {
        let ext = abs_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("text")
            .to_ascii_lowercase();
        return (ext, Vec::new());
    };
    if lang != SupportLang::Vue && lang.grammar().load().is_err() {
        return (lang.canonical_name().to_owned(), Vec::new());
    }

    let raw = outline::outline(source, lang);
    let mut out = Vec::new();
    for item in raw {
        if item.is_import {
            continue;
        }
        collect_item(&item, &mut out);
    }
    (lang.canonical_name().to_owned(), out)
}

fn collect_item(item: &Item, out: &mut Vec<ExtractedSymbol>) {
    let parent_name = item.entry.name.clone();
    out.push(ExtractedSymbol {
        name: item.entry.name.clone(),
        parent_name: None,
        kind: item.entry.symbol_type.name().to_owned(),
        signature: clip_sig(&item.entry.signature, 180),
        start_line: (item.entry.range.start.line + 1) as u32,
        end_line: (item.entry.range.end.line + 1) as u32,
        exported: item.is_exported,
    });
    for member in &item.members {
        out.push(ExtractedSymbol {
            name: member.entry.name.clone(),
            parent_name: Some(parent_name.clone()),
            kind: member.entry.symbol_type.name().to_owned(),
            signature: clip_sig(&member.entry.signature, 180),
            start_line: (member.entry.range.start.line + 1) as u32,
            end_line: (member.entry.range.end.line + 1) as u32,
            exported: member.is_public,
        });
    }
}

fn clip_sig(sig: &str, max_bytes: usize) -> String {
    let trimmed = sig.trim();
    if trimmed.len() <= max_bytes {
        return trimmed.to_owned();
    }
    let cut = trimmed.floor_char_boundary(max_bytes);
    format!("{}…", &trimmed[..cut])
}

static IMPORT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?m)^\s*(?:use\s+([A-Za-z0-9_:{}*]+)|import\s+(?:.+?\s+from\s+)?["']([^"']+)["']|from\s+([A-Za-z0-9_.]+)\s+import|import\s+([A-Za-z0-9_.]+)|#include\s*[<"]([^>"]+)[>"]|(?:const|let|var)\s+.*?require\(\s*["']([^"']+)["']\s*\))"#,
    )
    .expect("valid import regex")
});

fn extract_imports(source: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for cap in IMPORT_RE.captures_iter(source) {
        for idx in 1..=6 {
            if let Some(m) = cap.get(idx) {
                let s = m.as_str().trim();
                if !s.is_empty() && seen.insert(s.to_owned()) {
                    out.push(s.to_owned());
                    if out.len() >= MAX_IMPORTS_PER_FILE {
                        return out;
                    }
                }
                break;
            }
        }
    }
    out
}

static STOP_WORDS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    [
        "the", "and", "for", "with", "from", "into", "this", "that", "true", "false", "null",
        "none", "some", "self", "pub", "let", "var", "const", "return", "async", "await", "fn",
        "def", "class", "struct", "enum", "impl", "trait", "type", "import", "export", "public",
        "private", "protected", "static", "void", "string", "str", "int", "bool", "float",
        "usize", "i32", "i64", "u32", "u64", "vec", "option", "result", "err", "ok", "new",
        "get", "set", "run", "test", "tests", "mod", "use", "match", "else", "elif", "while",
        "loop", "break", "continue", "try", "catch", "finally", "throw", "super", "extends",
        "implements", "interface", "package", "func", "nil", "fmt", "std", "crate",
    ]
    .into_iter()
    .collect()
});

/// Extract bounded set of unique code identifiers (`len >= 3`) for fast centrality and reference filtering.
fn extract_identifier_tokens(source: &str) -> Vec<String> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    let bytes = source.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let ident = &source[start..i];
            if ident.len() >= 3 && ident.len() <= 64 {
                let lower = ident.to_ascii_lowercase();
                if !STOP_WORDS.contains(lower.as_str()) {
                    *counts.entry(ident).or_insert(0) += 1;
                }
            }
        } else {
            i += 1;
        }
    }

    let mut ranked: Vec<(&str, usize)> = counts.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    ranked
        .into_iter()
        .take(MAX_TOKENS_PER_FILE)
        .map(|(tok, _)| tok.to_owned())
        .collect()
}

fn is_indexable_extension(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return matches!(
            path.file_name().and_then(|n| n.to_str()),
            Some("Makefile" | "Dockerfile" | "Justfile" | "CMakeLists.txt")
        );
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "rs" | "ts"
            | "tsx"
            | "js"
            | "jsx"
            | "mjs"
            | "cjs"
            | "mts"
            | "cts"
            | "vue"
            | "py"
            | "pyi"
            | "go"
            | "java"
            | "kt"
            | "kts"
            | "c"
            | "h"
            | "cc"
            | "cpp"
            | "cxx"
            | "hh"
            | "hpp"
            | "cs"
            | "rb"
            | "swift"
            | "php"
            | "sh"
            | "bash"
            | "zsh"
            | "html"
            | "htm"
            | "css"
            | "scss"
            | "less"
            | "sql"
            | "toml"
            | "yaml"
            | "yml"
            | "json"
            | "md"
            | "markdown"
            | "proto"
            | "graphql"
            | "gql"
            | "svelte"
            | "astro"
            | "el"
            | "f90"
            | "f95"
            | "lua"
            | "zig"
    )
}
