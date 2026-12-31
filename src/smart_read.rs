//! Unified multi-source selector reader (`smart_read`):
//! - Multi-range & tail line selectors (`1-40,120-160,-20`, `100-200:raw`)
//! - Shared `ReadLedger` deduplication (`UNCHANGED` capsule & `UPDATED DIFF` deltas)
//! - Shared `omp_edit::EditStore` `[path#TAG]` hashline snapshot output
//! - In-process JSON / JSONL `jaq` query slicing
//! - Read-only SQLite schema & `SELECT` inspection
//! - Cached `.zip` / `.tar` / `.tar.gz` / `.tgz` archive member listing & reading
//! - Native Rust `pdf-inspector` PDF-to-Markdown conversion with OCR page reporting
//! - Jupyter `.ipynb` clean cell projection via `omp_edit::notebook`

use std::{
    collections::{HashMap, VecDeque},
    fmt::Write as _,
    fs::{self, File},
    io::{BufRead as _, BufReader, Read as _},
    path::{Path, PathBuf},
    sync::LazyLock,
    time::UNIX_EPOCH,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use flate2::read::GzDecoder;
use jaq_core::{
    Ctx, Exn, Vars, box_iter::box_once, compile::Compiler, data::JustLut,
    load::{Arena, File as JaqFile, Loader},
    native,
};
use jaq_json::Val;
use omp_edit::{
    Location,
    notebook::notebook_to_editable_text,
    store::EditStore,
    text::{normalize_to_lf, strip_bom},
};
use parking_lot::Mutex;
use pdf_inspector::{MarkdownOptions, PdfOptions, process_pdf_mem_with_options};
use rmcp::schemars::{self, JsonSchema};
use rusqlite::{Connection, OpenFlags, types::ValueRef};
use serde::Deserialize;
use serde_json::{Value, json};
use tar::Archive as TarArchive;
use zip::ZipArchive;

use crate::{
    path_guard::{display_relative, read_utf8_file, resolve_file_in_root, resolve_root},
    read_ledger::ReadLedger,
};

const MAX_READ_BYTES: u64 = 4 * 1024 * 1024;
const MAX_LARGE_STREAM_BYTES: u64 = 128 * 1024 * 1024;
const MAX_PDF_BYTES: u64 = 32 * 1024 * 1024;
const MAX_ARCHIVE_MEMBER_BYTES: u64 = 4 * 1024 * 1024;
const MAX_ARCHIVE_CACHE_ENTRIES: usize = 8;
const DEFAULT_SQLITE_ROW_LIMIT: usize = 50;
const MAX_SQLITE_ROW_LIMIT: usize = 500;
const DEFAULT_TEXT_LINE_LIMIT: usize = 250;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SmartReadInput {
    /// Absolute project root.
    pub root: PathBuf,
    /// Relative file path.
    #[serde(default)]
    pub file: Option<PathBuf>,
    /// Line ranges/tail (e.g. `"1-40,-15"`, `"10-20:raw"`).
    #[serde(default)]
    pub selector: Option<String>,
    /// 1-based start line.
    #[serde(default)]
    pub start_line: Option<usize>,
    /// 1-based end line.
    #[serde(default)]
    pub end_line: Option<usize>,
    /// Hashline header (default true).
    #[serde(default)]
    pub hashline: Option<bool>,
    /// `jq` filter for JSON/JSONL.
    #[serde(default)]
    pub json_query: Option<String>,
    /// Read-only SQL for SQLite.
    #[serde(default)]
    pub sqlite_query: Option<String>,
    /// Archive member path.
    #[serde(default)]
    pub archive_member: Option<String>,
    /// PDF page selector (e.g. `"1-3,7"`).
    #[serde(default)]
    pub pages: Option<String>,
    /// Max rows/items (default 50).
    #[serde(default)]
    pub limit: Option<usize>,
    /// Bypass ReadLedger cache.
    #[serde(default)]
    pub force: Option<bool>,
    /// Unified diff on change (default true).
    #[serde(default)]
    pub diff_only: Option<bool>,
    /// ReadLedger: `"status"`|`"clear"`.
    #[serde(default)]
    pub ledger_action: Option<String>,
    /// Redact secrets/`.env` (default true).
    #[serde(default)]
    pub redact_secrets: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct PdfMarkdownOutput {
    pub markdown: String,
    pub title: Option<String>,
    pub page_count: u32,
    pub pages_needing_ocr: Vec<u32>,
    pub has_encoding_issues: bool,
}

#[derive(Debug, Clone)]
struct ArchiveEntryInfo {
    path: String,
    size: u64,
    is_dir: bool,
}

#[derive(Debug, Clone)]
struct CachedArchiveIndex {
    identity: String,
    entries: Vec<ArchiveEntryInfo>,
}

static ARCHIVE_INDEX_CACHE: LazyLock<Mutex<HashMap<PathBuf, CachedArchiveIndex>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Execute a `smart_read` request (run via `spawn_blocking` in async handlers).
pub fn execute(
    input: SmartReadInput,
    ledger: Option<&ReadLedger>,
    edit_store: Option<&EditStore>,
) -> Result<String> {
    if let Some(action) = input.ledger_action.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        return match action.to_ascii_lowercase().as_str() {
            "status" => {
                let stats = ledger.map_or_else(
                    || json!({ "enabled": false, "tracked_views": 0 }),
                    ReadLedger::status,
                );
                Ok(serde_json::to_string_pretty(&stats)?)
            }
            "clear" => {
                let cleared = ledger.map_or(0, ReadLedger::clear);
                Ok(serde_json::to_string_pretty(&json!({ "cleared": cleared }))?)
            }
            other => bail!("unsupported ledger_action '{other}'; expected 'status' or 'clear'"),
        };
    }

    let root = resolve_root(&input.root)?;
    let rel_file = input
        .file
        .as_ref()
        .context("`file` is required unless `ledger_action` is set")?;
    let (abs, display) = resolve_readable_file(&root, rel_file)?;

    let ext = abs
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let lower_name = abs
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let magic = peek_magic(&abs)?;

    // 1. PDF
    if ext == "pdf" || magic.starts_with(b"%PDF-") {
        return read_pdf_file(&abs, &display, &input, ledger);
    }

    // 2. SQLite
    if matches!(ext.as_str(), "sqlite" | "sqlite3" | "db")
        || magic.starts_with(b"SQLite format 3\0")
    {
        return read_sqlite_file(&abs, &display, &input);
    }

    // 3. Archives (.zip, .tar, .tar.gz, .tgz)
    if ext == "zip"
        || ext == "tar"
        || ext == "tgz"
        || lower_name.ends_with(".tar.gz")
    {
        return read_archive_file(&abs, &display, &lower_name, &input);
    }

    // 4. Jupyter Notebook (.ipynb)
    if ext == "ipynb" {
        return read_notebook_file(&abs, &display, &input, ledger, edit_store);
    }

    // 5. Structured JSON / JSONL query
    if let Some(ref jq_filter) = input.json_query {
        let raw = read_utf8_file(&abs, MAX_READ_BYTES)?;
        let limit = input.limit.unwrap_or(100).clamp(1, 1000);
        let rendered = run_json_query(&display, &raw, jq_filter, limit)?;
        if let Some(ledger) = ledger {
            let view_key = format!("smart_read:jq={jq_filter}:limit={limit}");
            return Ok(ledger
                .check_and_record_text(
                    &abs,
                    &display,
                    &view_key,
                    raw.as_bytes(),
                    rendered,
                    input.force.unwrap_or(false),
                    input.diff_only.unwrap_or(true),
                )
                .into_text());
        }
        return Ok(rendered);
    }

    // 6. Default text/code file with multi-range selector + hashline + ReadLedger
    read_text_file(&root, &abs, &display, &input, ledger, edit_store)
}

fn resolve_readable_file(root: &Path, input: &Path) -> Result<(PathBuf, String)> {
    let spills = crate::output_budget::spills_dir();
    resolve_readable_file_with_spills_dir(root, input, spills.as_deref())
}

fn resolve_readable_file_with_spills_dir(
    root: &Path,
    input: &Path,
    spills_dir: Option<&Path>,
) -> Result<(PathBuf, String)> {
    match resolve_file_in_root(root, input) {
        Ok(abs) => {
            let display = display_relative(root, &abs);
            Ok((abs, display))
        }
        Err(primary_err) => {
            if let Some(spills) = spills_dir
                && let Ok(canon_spills) = crate::path_guard::canonicalize_clean(spills)
            {
                let joined = if input.is_absolute() {
                    input.to_path_buf()
                } else {
                    root.join(input)
                };
                if let Ok(canon_file) = crate::path_guard::canonicalize_clean(&joined)
                    && canon_file.starts_with(&canon_spills)
                    && canon_file.is_file()
                    && canon_file
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("log"))
                {
                    let display = canon_file.display().to_string();
                    return Ok((canon_file, display));
                }
            }
            Err(primary_err)
        }
    }
}

fn read_text_file(
    root: &Path,
    abs: &Path,
    display: &str,
    input: &SmartReadInput,
    ledger: Option<&ReadLedger>,
    edit_store: Option<&EditStore>,
) -> Result<String> {
    let file_len = fs::metadata(abs)
        .with_context(|| format!("stat {}", abs.display()))?
        .len();
    if file_len > MAX_READ_BYTES {
        let has_range = input
            .selector
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            || input.start_line.is_some()
            || input.end_line.is_some();
        if !has_range {
            bail!(
                "file '{display}' is {file_len} bytes (exceeds {MAX_READ_BYTES} byte full-read limit); pass `start_line`/`end_line` or `selector` (e.g. \"1-80\" or \"-50\") to stream a slice"
            );
        }
        return read_large_text_ranged(abs, display, file_len, input);
    }

    let raw = read_utf8_file(abs, MAX_READ_BYTES)?;
    let (_, without_bom) = strip_bom(&raw);
    let normalized = normalize_to_lf(without_bom);
    let do_redact =
        input.redact_secrets.unwrap_or(true) && !crate::redact::is_redaction_disabled_by_env();
    let redacted_full = if do_redact {
        Some(crate::redact::redact_secrets(&normalized, display))
    } else {
        None
    };
    let effective_text: &str = match redacted_full.as_ref() {
        Some(r) if r.count > 0 => &r.text,
        _ => &normalized,
    };
    let want_raw = selector_is_raw(input.selector.as_deref());
    let (lines, has_trailing_nl): (Vec<&str>, bool) = if want_raw {
        split_raw_lines(effective_text)
    } else if effective_text.is_empty() {
        (Vec::new(), false)
    } else {
        // Keep `split('\n')` in numbered/hashline mode to match `omp-edit` line numbering.
        (
            effective_text.split('\n').collect(),
            effective_text.ends_with('\n'),
        )
    };
    let raw_lines_for_diff: Option<Vec<&str>> = redacted_full
        .as_ref()
        .filter(|r| r.count > 0)
        .map(|_| {
            if want_raw {
                split_raw_lines(&normalized).0
            } else if normalized.is_empty() {
                Vec::new()
            } else {
                normalized.split('\n').collect()
            }
        });
    let total_lines = lines.len();

    let (ranges, is_raw, capped_notice) = resolve_requested_ranges(
        input.selector.as_deref(),
        input.start_line,
        input.end_line,
        total_lines,
    )?;
    let capped_notice = capped_notice.map(|_| default_cap_notice_for_file(display, total_lines));
    let use_hashline = input.hashline.unwrap_or(true) && !is_raw;

    let mut seen_lines: Vec<u32> = Vec::new();
    let mut redacted_in_slice = 0usize;
    let mut body = String::new();
    for (idx, &(start, end)) in ranges.iter().enumerate() {
        if idx > 0 {
            if is_raw {
                if !body.is_empty() && !body.ends_with('\n') {
                    body.push('\n');
                }
            } else {
                body.push_str("...\n");
            }
        }
        if total_lines == 0 || start > end {
            continue;
        }
        for line_no in start..=end {
            seen_lines.push(line_no as u32);
            let line = lines[line_no - 1];
            if let Some(ref orig_lines) = raw_lines_for_diff
                && orig_lines.get(line_no - 1).copied() != Some(line)
            {
                redacted_in_slice += 1;
            }
            if is_raw {
                body.push_str(line);
                if line_no < total_lines || has_trailing_nl {
                    body.push('\n');
                }
            } else {
                let _ = writeln!(body, "{line_no}:{line}");
            }
        }
    }

    let mut rendered = if use_hashline {
        let mut out = if redacted_in_slice > 0 {
            // Never register redacted content into EditStore so hashline edits cannot write `[REDACTED]` to disk.
            format!("[{display}#REDACTED] ({total_lines} lines)\n{body}")
        } else {
            let tag = if let Some(store) = edit_store {
                store.record(&Location::Disk(abs.to_path_buf()), &normalized, Some(&seen_lines))
            } else {
                omp_edit::store::file_hash(&normalized)
            };
            format!("[{display}#{tag}] ({total_lines} lines)\n{body}")
        };
        if let Some(note) = capped_notice {
            out.push_str(&note);
        }
        out
    } else {
        let mut out = body;
        if let Some(note) = capped_notice {
            out.push_str(&note);
        }
        out
    };

    if redacted_in_slice > 0 {
        if !rendered.ends_with('\n') {
            rendered.push('\n');
        }
        let _ = writeln!(
            rendered,
            "[omp-redact: {redacted_in_slice} secret line(s) redacted; pass redact_secrets=false for raw]"
        );
    }

    if !is_raw {
        let pitfalls =
            crate::memory::memories_for_files(root, &[display.to_owned()], &["pitfall"], 1);
        if let Some(p) = pitfalls.first() {
            if !rendered.ends_with('\n') {
                rendered.push('\n');
            }
            let _ = writeln!(
                rendered,
                "[omp-memory pitfall #{}] {}: {}",
                p.id, p.title, p.snippet
            );
        }
    }

    if let Some(ledger) = ledger {
        let view_key = format!(
            "smart_read:sel={:?}:start={:?}:end={:?}:hl={use_hashline}:raw={is_raw}:redact={do_redact}",
            input.selector, input.start_line, input.end_line
        );
        return Ok(ledger
            .check_and_record_text(
                abs,
                display,
                &view_key,
                raw.as_bytes(),
                rendered,
                input.force.unwrap_or(false),
                input.diff_only.unwrap_or(true),
            )
            .into_text());
    }
    Ok(rendered)
}

fn read_large_text_ranged(
    abs: &Path,
    display: &str,
    file_len: u64,
    input: &SmartReadInput,
) -> Result<String> {
    ensure!(
        file_len <= MAX_LARGE_STREAM_BYTES,
        "file '{display}' is {file_len} bytes, exceeding {MAX_LARGE_STREAM_BYTES} byte streaming limit"
    );
    let mut probe = File::open(abs).with_context(|| format!("open {}", abs.display()))?;
    let mut head = [0u8; 4096];
    let n = probe.read(&mut head)?;
    ensure!(
        !head[..n].contains(&0),
        "expected UTF-8 text file (NUL byte found): {display}"
    );
    drop(probe);

    let sel_raw = input.selector.as_deref().map(str::trim).unwrap_or("");
    let is_raw = selector_is_raw(input.selector.as_deref());
    let cleaned_sel = sel_raw.strip_suffix(":raw").unwrap_or(sel_raw).trim();
    const MAX_STREAM_LINES: usize = 500;

    // Tail-only selector (e.g. `-50`): stream through a bounded ring buffer.
    if cleaned_sel.starts_with('-') && !cleaned_sel.contains(',') {
        let count: usize = cleaned_sel[1..]
            .trim()
            .parse()
            .with_context(|| format!("invalid tail selector '{cleaned_sel}'"))?;
        let keep = count.clamp(1, MAX_STREAM_LINES);
        let file = File::open(abs).with_context(|| format!("open {}", abs.display()))?;
        let mut reader = BufReader::new(file);
        let mut ring: VecDeque<(usize, String)> = VecDeque::with_capacity(keep);
        let mut buf = String::new();
        let mut line_no = 0usize;
        loop {
            buf.clear();
            let read = reader.read_line(&mut buf)?;
            if read == 0 {
                break;
            }
            line_no += 1;
            let clean = buf.trim_end_matches(['\r', '\n']).to_owned();
            if ring.len() == keep {
                ring.pop_front();
            }
            ring.push_back((line_no, clean));
        }
        let mut out = if is_raw {
            String::new()
        } else {
            format!(
                "[{display}] (large file: {:.1} MiB, {line_no} lines, streamed tail -{keep})\n",
                (file_len as f64) / (1024.0 * 1024.0)
            )
        };
        for (lno, text) in ring {
            if is_raw {
                let _ = writeln!(out, "{text}");
            } else {
                let _ = writeln!(out, "{lno}:{text}");
            }
        }
        return Ok(out);
    }

    // Forward ranges from `selector` or `start_line`/`end_line`: stop immediately past `max_end`.
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    if !cleaned_sel.is_empty() {
        for part in cleaned_sel.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            ensure!(
                !part.starts_with('-'),
                "cannot combine tail selector '{part}' with forward ranges on >4 MiB file; request tail separately"
            );
            if let Some((a, b)) = part.split_once('-') {
                let start: usize = a
                    .trim()
                    .parse()
                    .with_context(|| format!("invalid range start in '{part}'"))?;
                let end: usize = if b.trim().is_empty() {
                    start.saturating_add(MAX_STREAM_LINES - 1)
                } else {
                    b.trim()
                        .parse()
                        .with_context(|| format!("invalid range end in '{part}'"))?
                };
                ensure!(start >= 1 && end >= start, "invalid line range '{part}'");
                ranges.push((start, end));
            } else {
                let line: usize = part
                    .parse()
                    .with_context(|| format!("invalid line number '{part}'"))?;
                ensure!(line >= 1, "line numbers are 1-based");
                ranges.push((line, line));
            }
        }
    } else {
        let start = input.start_line.unwrap_or(1).max(1);
        let end = input
            .end_line
            .unwrap_or_else(|| start.saturating_add(MAX_STREAM_LINES - 1))
            .max(start);
        ranges.push((start, end));
    }

    let max_end = ranges
        .iter()
        .map(|&(_, e)| e)
        .max()
        .unwrap_or(1);

    let file = File::open(abs).with_context(|| format!("open {}", abs.display()))?;
    let mut reader = BufReader::new(file);
    let mut buf = String::new();
    let mut line_no = 0usize;
    let mut emitted = 0usize;
    let mut capped = false;
    let mut body = String::new();
    while line_no < max_end {
        buf.clear();
        let read = reader.read_line(&mut buf)?;
        if read == 0 {
            break;
        }
        line_no += 1;
        if ranges.iter().any(|&(s, e)| line_no >= s && line_no <= e) {
            if emitted >= MAX_STREAM_LINES {
                capped = true;
                break;
            }
            let clean = buf.trim_end_matches(['\r', '\n']);
            if is_raw {
                let _ = writeln!(body, "{clean}");
            } else {
                let _ = writeln!(body, "{line_no}:{clean}");
            }
            emitted += 1;
        }
    }

    let do_redact =
        input.redact_secrets.unwrap_or(true) && !crate::redact::is_redaction_disabled_by_env();
    let mut redacted_count = 0usize;
    let body = if do_redact {
        let r = crate::redact::redact_secrets(&body, display);
        redacted_count = r.count;
        r.text
    } else {
        body
    };

    let mut out = if is_raw {
        body
    } else {
        format!(
            "[{display}] (large file: {:.1} MiB, streamed slice)\n{body}",
            (file_len as f64) / (1024.0 * 1024.0)
        )
    };
    if redacted_count > 0 {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        let _ = writeln!(
            out,
            "[omp-redact: {redacted_count} secret(s) redacted; pass redact_secrets=false for raw]"
        );
    }
    if capped {
        let _ = writeln!(
            out,
            "[stream capped at {MAX_STREAM_LINES} lines; request narrower ranges to read more]"
        );
    }
    Ok(out)
}

fn read_notebook_file(
    abs: &Path,
    display: &str,
    input: &SmartReadInput,
    ledger: Option<&ReadLedger>,
    edit_store: Option<&EditStore>,
) -> Result<String> {
    let raw = read_utf8_file(abs, MAX_READ_BYTES)?;
    let projected = notebook_to_editable_text(&raw, display)
        .map_err(|e| anyhow!("{e}"))?;
    let want_raw = selector_is_raw(input.selector.as_deref());
    let (lines, has_trailing_nl): (Vec<&str>, bool) = if want_raw {
        split_raw_lines(&projected)
    } else if projected.is_empty() {
        (Vec::new(), false)
    } else {
        (projected.split('\n').collect(), projected.ends_with('\n'))
    };
    let total_lines = lines.len();
    let (ranges, is_raw, capped_notice) = resolve_requested_ranges(
        input.selector.as_deref(),
        input.start_line,
        input.end_line,
        total_lines,
    )?;
    let use_hashline = input.hashline.unwrap_or(true) && !is_raw;

    let mut seen_lines = Vec::new();
    let mut body = String::new();
    for (idx, &(start, end)) in ranges.iter().enumerate() {
        if idx > 0 {
            if is_raw {
                if !body.is_empty() && !body.ends_with('\n') {
                    body.push('\n');
                }
            } else {
                body.push_str("...\n");
            }
        }
        if total_lines == 0 || start > end {
            continue;
        }
        for line_no in start..=end {
            seen_lines.push(line_no as u32);
            let line = lines[line_no - 1];
            if is_raw {
                body.push_str(line);
                if line_no < total_lines || has_trailing_nl {
                    body.push('\n');
                }
            } else {
                let _ = writeln!(body, "{line_no}:{line}");
            }
        }
    }

    let rendered = if use_hashline {
        let tag = if let Some(store) = edit_store {
            store.record(&Location::Disk(abs.to_path_buf()), &projected, Some(&seen_lines))
        } else {
            omp_edit::store::file_hash(&projected)
        };
        let mut out = format!("[{display}#{tag}] (notebook, {total_lines} projected lines)\n{body}");
        if let Some(note) = capped_notice {
            out.push_str(&note);
        }
        out
    } else {
        let mut out = body;
        if let Some(note) = capped_notice {
            out.push_str(&note);
        }
        out
    };

    if let Some(ledger) = ledger {
        let view_key = format!(
            "smart_read:ipynb:sel={:?}:start={:?}:end={:?}:hl={use_hashline}:raw={is_raw}",
            input.selector, input.start_line, input.end_line
        );
        return Ok(ledger
            .check_and_record_text(
                abs,
                display,
                &view_key,
                raw.as_bytes(),
                rendered,
                input.force.unwrap_or(false),
                input.diff_only.unwrap_or(true),
            )
            .into_text());
    }
    Ok(rendered)
}

/// Convert PDF bytes to Markdown with optional page slicing.
pub fn convert_pdf_bytes_to_markdown(
    bytes: &[u8],
    pages_selector: Option<&str>,
) -> Result<PdfMarkdownOutput> {
    let options = PdfOptions::new().markdown(MarkdownOptions {
        include_page_numbers: true,
        ..Default::default()
    });
    let converted = process_pdf_mem_with_options(bytes, options)
        .map_err(|e| anyhow!("PDF conversion failed: {e}"))?;
    let full_md = match converted.markdown {
        Some(md) => md,
        None if !converted.pages_needing_ocr.is_empty() => String::new(),
        None => bail!("PDF conversion failed: converter returned no Markdown"),
    };
    let markdown = if let Some(sel) = pages_selector.map(str::trim).filter(|s| !s.is_empty()) {
        slice_pdf_pages(&full_md, sel, converted.page_count as usize)?
    } else {
        full_md
    };
    Ok(PdfMarkdownOutput {
        markdown,
        title: converted.title,
        page_count: converted.page_count,
        pages_needing_ocr: converted.pages_needing_ocr,
        has_encoding_issues: converted.has_encoding_issues,
    })
}

fn read_pdf_file(
    abs: &Path,
    display: &str,
    input: &SmartReadInput,
    ledger: Option<&ReadLedger>,
) -> Result<String> {
    let meta = fs::metadata(abs).with_context(|| format!("stat {}", abs.display()))?;
    ensure!(
        meta.len() <= MAX_PDF_BYTES,
        "PDF '{}' is {} bytes, exceeding {} byte limit",
        display,
        meta.len(),
        MAX_PDF_BYTES
    );
    let bytes = fs::read(abs).with_context(|| format!("read PDF {}", abs.display()))?;
    let converted = convert_pdf_bytes_to_markdown(&bytes, input.pages.as_deref())?;

    let mut out = format!("# PDF: {display} ({} pages)", converted.page_count);
    if let Some(ref title) = converted.title {
        let _ = write!(out, " — {title}");
    }
    out.push('\n');
    if !converted.pages_needing_ocr.is_empty() {
        let _ = writeln!(out, "Pages needing OCR: {:?}", converted.pages_needing_ocr);
    }
    if converted.has_encoding_issues {
        out.push_str("Warning: PDF text encoding issues detected.\n");
    }
    out.push('\n');
    if let Some(ref sel) = input.selector {
        let lines: Vec<&str> = converted.markdown.lines().collect();
        let (ranges, _, _) = resolve_requested_ranges(Some(sel), None, None, lines.len())?;
        for (start, end) in ranges {
            for line_no in start..=end {
                let _ = writeln!(out, "{line_no}:{}", lines[line_no - 1]);
            }
        }
    } else {
        out.push_str(&converted.markdown);
    }

    if let Some(ledger) = ledger {
        let view_key = format!("smart_read:pdf:pages={:?}:sel={:?}", input.pages, input.selector);
        return Ok(ledger
            .check_and_record_text(
                abs,
                display,
                &view_key,
                &bytes,
                out,
                input.force.unwrap_or(false),
                input.diff_only.unwrap_or(true),
            )
            .into_text());
    }
    Ok(out)
}

fn slice_pdf_pages(markdown: &str, selector: &str, total_pages: usize) -> Result<String> {
    let (ranges, _) = parse_line_ranges(selector, total_pages.max(1))?;
    let mut selected = std::collections::BTreeSet::new();
    for (s, e) in ranges {
        for p in s..=e {
            selected.insert(p);
        }
    }

    let mut out = String::new();
    let mut current_page: Option<usize> = None;
    let mut matched_marker = false;
    for line in markdown.split_inclusive('\n') {
        if let Some(page_num) = parse_page_marker(line.trim()) {
            matched_marker = true;
            current_page = Some(page_num);
        }
        if current_page.is_some_and(|p| selected.contains(&p)) {
            out.push_str(line);
        }
    }
    if !matched_marker {
        return Ok(markdown.to_owned());
    }
    Ok(out)
}

fn parse_page_marker(line: &str) -> Option<usize> {
    let rest = line.strip_prefix("<!-- Page ")?.strip_suffix(" -->")?;
    rest.trim().parse::<usize>().ok()
}

fn probe_sqlite_readable(conn: &Connection) -> rusqlite::Result<()> {
    let mut stmt = conn.prepare("SELECT 1 FROM sqlite_master LIMIT 1")?;
    let mut rows = stmt.query([])?;
    let _ = rows.next()?;
    Ok(())
}

/// Open a SQLite database strictly read-only, falling back to `?mode=ro&immutable=1`
/// when standard read-only open/probe fails (e.g. WAL-mode DBs in read-only directories
/// or without `-wal`/`-shm` sidecars on macOS).
fn open_sqlite_readonly(abs: &Path, display: &str) -> Result<Connection> {
    let primary_err = match Connection::open_with_flags(
        abs,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) {
        Ok(conn) => match probe_sqlite_readable(&conn) {
            Ok(()) => {
                let _ = conn.execute_batch("PRAGMA query_only = ON;");
                return Ok(conn);
            }
            Err(err) => err,
        },
        Err(err) => err,
    };

    if let Ok(mut uri) = url::Url::from_file_path(abs) {
        uri.set_query(Some("mode=ro&immutable=1"));
        if let Ok(conn) = Connection::open_with_flags(
            uri.as_str(),
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_URI,
        ) && probe_sqlite_readable(&conn).is_ok()
        {
            let _ = conn.execute_batch("PRAGMA query_only = ON;");
            return Ok(conn);
        }
    }

    Err(primary_err).with_context(|| format!("open SQLite database read-only: {display}"))
}

fn read_sqlite_file(abs: &Path, display: &str, input: &SmartReadInput) -> Result<String> {
    let conn = open_sqlite_readonly(abs, display)?;
    let limit = input
        .limit
        .unwrap_or(DEFAULT_SQLITE_ROW_LIMIT)
        .clamp(1, MAX_SQLITE_ROW_LIMIT);

    if let Some(query) = input.sqlite_query.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        validate_readonly_sql(query)?;
        let mut stmt = conn
            .prepare(query)
            .with_context(|| format!("prepare SQLite query on {display}"))?;
        let columns: Vec<String> = stmt.column_names().into_iter().map(str::to_owned).collect();
        let col_count = columns.len();
        let mut rows_out = Vec::new();
        let mut truncated = false;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            if rows_out.len() >= limit {
                truncated = true;
                break;
            }
            let mut obj = serde_json::Map::with_capacity(col_count);
            for (idx, col) in columns.iter().enumerate() {
                let val = sqlite_value_to_json(row.get_ref(idx)?);
                obj.insert(col.clone(), val);
            }
            rows_out.push(Value::Object(obj));
        }
        return Ok(serde_json::to_string_pretty(&json!({
            "database": display,
            "query": query,
            "columns": columns,
            "row_count": rows_out.len(),
            "truncated": truncated,
            "rows": rows_out,
        }))?);
    }

    // Schema overview: list tables/views with CREATE SQL and row counts.
    let mut stmt = conn.prepare(
        "SELECT name, type, sql FROM sqlite_master
         WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite_%'
         ORDER BY type, name",
    )?;
    let mut tables = Vec::new();
    let entries: Vec<(String, String, Option<String>)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<std::result::Result<_, _>>()?;
    for (name, obj_type, sql) in entries {
        let escaped = name.replace('"', "\"\"");
        let count_sql = format!("SELECT COUNT(*) FROM \"{escaped}\"");
        let row_count: Option<i64> = conn.query_row(&count_sql, [], |r| r.get(0)).ok();
        tables.push(json!({
            "name": name,
            "type": obj_type,
            "rows": row_count,
            "sql": sql,
        }));
    }
    Ok(serde_json::to_string_pretty(&json!({
        "database": display,
        "table_count": tables.len(),
        "tables": tables,
    }))?)
}

fn validate_readonly_sql(query: &str) -> Result<()> {
    // Reject multiple statements and write keywords even in addition to SQLITE_OPEN_READ_ONLY.
    let trimmed = query.trim().trim_end_matches(';').trim();
    ensure!(
        !trimmed.contains(';'),
        "sqlite_query must be a single read-only statement"
    );
    let upper = trimmed.to_ascii_uppercase();
    let allowed_prefix = upper.starts_with("SELECT ")
        || upper.starts_with("SELECT\n")
        || upper.starts_with("WITH ")
        || upper.starts_with("WITH\n")
        || upper.starts_with("EXPLAIN ")
        || upper.starts_with("PRAGMA ");
    ensure!(
        allowed_prefix,
        "sqlite_query only permits read-only SELECT, WITH, EXPLAIN, or PRAGMA statements"
    );
    if upper.starts_with("PRAGMA ") && upper.contains('=') {
        bail!("write PRAGMA statements are not permitted in read-only smart_read");
    }
    for forbidden in [
        "INSERT ", "UPDATE ", "DELETE ", "DROP ", "ALTER ", "CREATE ", "REPLACE ", "ATTACH ",
        "DETACH ", "VACUUM", "REINDEX",
    ] {
        ensure!(
            !upper.contains(forbidden),
            "forbidden write keyword '{}' in read-only sqlite_query",
            forbidden.trim()
        );
    }
    Ok(())
}

fn sqlite_value_to_json(val: ValueRef<'_>) -> Value {
    match val {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => json!(i),
        ValueRef::Real(f) => json!(f),
        ValueRef::Text(bytes) => json!(String::from_utf8_lossy(bytes)),
        ValueRef::Blob(bytes) => json!(format!("<blob {} bytes>", bytes.len())),
    }
}

fn read_archive_file(
    abs: &Path,
    display: &str,
    lower_name: &str,
    input: &SmartReadInput,
) -> Result<String> {
    let is_zip = lower_name.ends_with(".zip");
    let is_targz = lower_name.ends_with(".tar.gz") || lower_name.ends_with(".tgz");
    let is_tar = lower_name.ends_with(".tar");

    if let Some(member) = input.archive_member.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        validate_archive_member_path(member)?;
        let bytes = if is_zip {
            extract_zip_member(abs, member)?
        } else if is_targz {
            extract_tar_gz_member(abs, member)?
        } else if is_tar {
            extract_tar_member(abs, member)?
        } else {
            bail!("unsupported archive format for {display}");
        };
        let text = String::from_utf8(bytes)
            .with_context(|| format!("archive member '{member}' is not valid UTF-8"))?;

        if let Some(ref jq_filter) = input.json_query {
            let limit = input.limit.unwrap_or(100).clamp(1, 1000);
            return run_json_query(&format!("{display}:{member}"), &text, jq_filter, limit);
        }

        let lines: Vec<&str> = text.lines().collect();
        let (ranges, is_raw, capped) = resolve_requested_ranges(
            input.selector.as_deref(),
            input.start_line,
            input.end_line,
            lines.len(),
        )?;
        let mut out = format!("# {display}:{member} ({} lines)\n", lines.len());
        for (idx, (start, end)) in ranges.into_iter().enumerate() {
            if idx > 0 {
                out.push_str("...\n");
            }
            for lno in start..=end {
                if is_raw {
                    let _ = writeln!(out, "{}", lines[lno - 1]);
                } else {
                    let _ = writeln!(out, "{lno}:{}", lines[lno - 1]);
                }
            }
        }
        if let Some(note) = capped {
            out.push_str(&note);
        }
        return Ok(out);
    }

    // List archive entries with (path, mtime, len) cache
    let entries = load_archive_entries_cached(abs, is_zip, is_targz)?;
    let limit = input.limit.unwrap_or(200).clamp(1, 500);
    let shown: Vec<Value> = entries
        .iter()
        .take(limit)
        .map(|e| {
            json!({
                "path": e.path,
                "size": e.size,
                "dir": e.is_dir,
            })
        })
        .collect();
    Ok(serde_json::to_string_pretty(&json!({
        "archive": display,
        "total_entries": entries.len(),
        "shown": shown.len(),
        "entries": shown,
    }))?)
}

fn load_archive_entries_cached(
    abs: &Path,
    is_zip: bool,
    is_targz: bool,
) -> Result<Vec<ArchiveEntryInfo>> {
    let meta = fs::metadata(abs)?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    let identity = format!("{}:{}", meta.len(), mtime);

    {
        let cache = ARCHIVE_INDEX_CACHE.lock();
        if let Some(hit) = cache.get(abs)
            && hit.identity == identity
        {
            return Ok(hit.entries.clone());
        }
    }

    let mut entries = Vec::new();
    if is_zip {
        let file = File::open(abs)?;
        let mut archive = ZipArchive::new(BufReader::new(file))?;
        for i in 0..archive.len() {
            let entry = archive.by_index_raw(i)?;
            entries.push(ArchiveEntryInfo {
                path: entry.name().to_owned(),
                size: entry.size(),
                is_dir: entry.is_dir(),
            });
        }
    } else if is_targz {
        let file = File::open(abs)?;
        let mut archive = TarArchive::new(GzDecoder::new(BufReader::new(file)));
        for entry in archive.entries()? {
            let entry = entry?;
            let path = entry.path()?.to_string_lossy().into_owned();
            entries.push(ArchiveEntryInfo {
                path,
                size: entry.size(),
                is_dir: entry.header().entry_type().is_dir(),
            });
        }
    } else {
        let file = File::open(abs)?;
        let mut archive = TarArchive::new(BufReader::new(file));
        for entry in archive.entries()? {
            let entry = entry?;
            let path = entry.path()?.to_string_lossy().into_owned();
            entries.push(ArchiveEntryInfo {
                path,
                size: entry.size(),
                is_dir: entry.header().entry_type().is_dir(),
            });
        }
    }

    let mut cache = ARCHIVE_INDEX_CACHE.lock();
    if cache.len() >= MAX_ARCHIVE_CACHE_ENTRIES {
        cache.clear();
    }
    cache.insert(
        abs.to_path_buf(),
        CachedArchiveIndex {
            identity,
            entries: entries.clone(),
        },
    );
    Ok(entries)
}

fn validate_archive_member_path(member: &str) -> Result<()> {
    let norm = member.replace('\\', "/");
    ensure!(
        !norm.starts_with('/') && !norm.split('/').any(|seg| seg == ".."),
        "invalid archive_member path '{member}': path traversal not allowed"
    );
    Ok(())
}

fn extract_zip_member(abs: &Path, member: &str) -> Result<Vec<u8>> {
    let file = File::open(abs)?;
    let mut archive = ZipArchive::new(BufReader::new(file))?;
    let mut entry = archive
        .by_name(member)
        .with_context(|| format!("member '{member}' not found in zip archive"))?;
    ensure!(
        entry.size() <= MAX_ARCHIVE_MEMBER_BYTES,
        "archive member '{member}' is {} bytes, exceeding {} byte limit",
        entry.size(),
        MAX_ARCHIVE_MEMBER_BYTES
    );
    let mut buf = Vec::new();
    let mut limited = (&mut entry).take(MAX_ARCHIVE_MEMBER_BYTES + 1);
    limited.read_to_end(&mut buf)?;
    ensure!(
        (buf.len() as u64) <= MAX_ARCHIVE_MEMBER_BYTES,
        "archive member '{member}' exceeded {} byte safety cap",
        MAX_ARCHIVE_MEMBER_BYTES
    );
    Ok(buf)
}

fn extract_tar_gz_member(abs: &Path, member: &str) -> Result<Vec<u8>> {
    let file = File::open(abs)?;
    let mut archive = TarArchive::new(GzDecoder::new(BufReader::new(file)));
    read_tar_member_from_archive(&mut archive, member)
}

fn extract_tar_member(abs: &Path, member: &str) -> Result<Vec<u8>> {
    let file = File::open(abs)?;
    let mut archive = TarArchive::new(BufReader::new(file));
    read_tar_member_from_archive(&mut archive, member)
}

fn read_tar_member_from_archive<R: std::io::Read>(
    archive: &mut TarArchive<R>,
    member: &str,
) -> Result<Vec<u8>> {
    let want = member.trim_start_matches("./");
    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.to_string_lossy().replace('\\', "/");
        let clean = path.trim_start_matches("./");
        if clean == want {
            ensure!(
                entry.size() <= MAX_ARCHIVE_MEMBER_BYTES,
                "archive member '{member}' is {} bytes, exceeding {} byte limit",
                entry.size(),
                MAX_ARCHIVE_MEMBER_BYTES
            );
            let mut buf = Vec::new();
            let mut limited = (&mut entry).take(MAX_ARCHIVE_MEMBER_BYTES + 1);
            limited.read_to_end(&mut buf)?;
            ensure!(
                (buf.len() as u64) <= MAX_ARCHIVE_MEMBER_BYTES,
                "archive member '{member}' exceeded {} byte safety cap",
                MAX_ARCHIVE_MEMBER_BYTES
            );
            return Ok(buf);
        }
    }
    bail!("member '{member}' not found in tar archive")
}

/// Execute an in-process `jaq` filter against JSON or JSONL/NDJSON text.
pub fn run_json_query(display: &str, raw: &str, filter_src: &str, limit: usize) -> Result<String> {
    let arena = Arena::default();
    let loader = Loader::new(
        jaq_core::defs()
            .chain(jaq_std::defs())
            .chain(jaq_json::defs()),
    );
    let modules = loader
        .load(
            &arena,
            JaqFile {
                code: filter_src,
                path: (),
            },
        )
        .map_err(|errs| anyhow!("invalid jq query '{filter_src}': {}", format_jaq_load_errors(errs)))?;
    let extra_funs = [
        native::run::<JustLut<Val>>(("debug", native::v(0), |cv| box_once(Ok(cv.1)))),
        native::run::<JustLut<Val>>(("halt_error", native::v(1), |_cv| {
            box_once(Err(Exn::from(jaq_core::Error::str("halt_error".to_owned()))))
        })),
    ];
    let filter = Compiler::default()
        .with_funs(
            jaq_core::funs()
                .chain(jaq_std::funs())
                .chain(jaq_json::funs())
                .chain(extra_funs),
        )
        .compile(modules)
        .map_err(|errs| {
            anyhow!(
                "compile jq query '{filter_src}': {}",
                format_jaq_compile_errors(errs)
            )
        })?;

    let inputs = parse_json_or_jsonl(raw, display)?;
    let ctx = Ctx::<JustLut<Val>>::new(&filter.lut, Vars::new([]));

    let mut results: Vec<Value> = Vec::new();
    let mut truncated = false;
    'outer: for input_val in inputs {
        for out in filter.id.run((ctx.clone(), input_val)) {
            if results.len() >= limit {
                truncated = true;
                break 'outer;
            }
            let val = out.map_err(|e| anyhow!("jq evaluation error: {}", format_jaq_exn(e)))?;
            let serde_val: Value = serde_json::from_str(&val.to_string())
                .unwrap_or_else(|_| Value::String(val.to_string()));
            results.push(serde_val);
        }
    }

    let payload = if results.len() == 1 && !truncated {
        results.into_iter().next().unwrap()
    } else {
        json!({
            "file": display,
            "query": filter_src,
            "count": results.len(),
            "truncated": truncated,
            "results": results,
        })
    };
    Ok(serde_json::to_string_pretty(&payload)?)
}

fn format_jaq_load_errors<P>(errs: jaq_core::load::Errors<&str, P>) -> String {
    let mut parts = Vec::new();
    for (file, err) in errs {
        match err {
            jaq_core::load::Error::Io(io_errs) => {
                for (_, msg) in io_errs {
                    parts.push(msg);
                }
            }
            jaq_core::load::Error::Parse(parse_errs) => {
                for (msg, span) in parse_errs {
                    if let Some((start, end)) = span {
                        let snippet = file.code.get(start..end).unwrap_or("").trim();
                        if snippet.is_empty() {
                            parts.push(format!("{msg} at byte {start}"));
                        } else {
                            parts.push(format!("{msg} near '{snippet}' (byte {start})"));
                        }
                    } else {
                        parts.push(msg);
                    }
                }
            }
        }
    }
    if parts.is_empty() {
        "syntax error".to_owned()
    } else {
        parts.join("; ")
    }
}

fn format_jaq_compile_errors<P>(errs: jaq_core::compile::Errors<&str, P>) -> String {
    let mut parts = Vec::new();
    for (_, list) in errs {
        for (at, msg) in list {
            let trimmed = at.trim();
            if trimmed.is_empty() {
                parts.push(msg.to_string());
            } else {
                parts.push(format!("{msg}: '{trimmed}'"));
            }
        }
    }
    if parts.is_empty() {
        "compile error".to_owned()
    } else {
        parts.join("; ")
    }
}

fn format_jaq_exn(exn: Exn<'_, Val>) -> String {
    match exn.get_err() {
        Ok(err) => match err.into_val() {
            Val::TStr(bytes) | Val::BStr(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            other => other.to_string(),
        },
        Err(other) => match other.get_halt() {
            Ok(code) => format!("halted with exit code {code}"),
            Err(e) => format!("{e:?}"),
        },
    }
}

fn parse_json_or_jsonl(raw: &str, display: &str) -> Result<Vec<Val>> {
    let trimmed = raw.strip_prefix('\u{feff}').unwrap_or(raw).trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    if let Ok(single) = jaq_json::read::parse_single(trimmed.as_bytes()) {
        return Ok(vec![single]);
    }
    // Fallback to JSONL / NDJSON stream (one JSON value per non-empty line).
    let mut vals = Vec::new();
    for (idx, line) in trimmed.lines().enumerate() {
        let l = line.trim();
        if l.is_empty() {
            continue;
        }
        let parsed = jaq_json::read::parse_single(l.as_bytes())
            .map_err(|e| anyhow!("invalid JSON/JSONL in {display} at line {}: {e}", idx + 1))?;
        vals.push(parsed);
    }
    Ok(vals)
}

pub type ResolvedRanges = (Vec<(usize, usize)>, bool, Option<String>);

fn collect_selector_parts(raw_sel: &str) -> (Vec<&str>, bool) {
    let mut is_raw = false;
    let mut range_parts = Vec::new();
    for segment in raw_sel.trim().trim_start_matches(':').split(':') {
        let seg = segment.trim();
        if seg.is_empty() {
            continue;
        }
        if seg.eq_ignore_ascii_case("raw") {
            is_raw = true;
        } else {
            range_parts.push(seg);
        }
    }
    (range_parts, is_raw)
}

fn selector_is_raw(selector: Option<&str>) -> bool {
    selector.is_some_and(|sel| collect_selector_parts(sel).1)
}

/// Split raw text into logical lines without a phantom trailing empty line caused by a final `\n`.
fn split_raw_lines(text: &str) -> (Vec<&str>, bool) {
    if text.is_empty() {
        return (Vec::new(), false);
    }
    let has_trailing_nl = text.ends_with('\n');
    let trimmed = text.strip_suffix('\n').unwrap_or(text);
    (trimmed.split('\n').collect(), has_trailing_nl)
}

fn is_tree_sitter_code_file(display: &str) -> bool {
    matches!(
        Path::new(display)
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some(
            "rs" | "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "py" | "go" | "java" | "c"
                | "cc" | "cpp" | "h" | "hpp" | "cs" | "rb" | "php" | "swift" | "kt" | "vue"
                | "sh" | "bash" | "zsh"
        )
    )
}

fn default_cap_notice(total_lines: usize) -> String {
    format!(
        "... [showing lines 1-{DEFAULT_TEXT_LINE_LIMIT} of {total_lines}; pass selector (e.g. \"{}-{total_lines}\" or \"-50\") or use code_summary/code_outline]\n",
        DEFAULT_TEXT_LINE_LIMIT + 1
    )
}

fn default_cap_notice_for_file(display: &str, total_lines: usize) -> String {
    if total_lines > 300 && is_tree_sitter_code_file(display) {
        format!(
            "... [showing lines 1-{DEFAULT_TEXT_LINE_LIMIT} of {total_lines}; pass selector (e.g. \"{}-{total_lines}\" or \"-50\"); tip: use code_summary or code_outline for full structure]\n",
            DEFAULT_TEXT_LINE_LIMIT + 1
        )
    } else {
        default_cap_notice(total_lines)
    }
}

/// Parse OMP-style multi-range / tail line selectors (e.g. `"1-40,120-160,-20"`, `"-50"`, `"10-25:raw"`).
pub fn resolve_requested_ranges(
    selector: Option<&str>,
    start_line: Option<usize>,
    end_line: Option<usize>,
    total_lines: usize,
) -> Result<ResolvedRanges> {
    if total_lines == 0 {
        if let Some(sel) = selector.map(str::trim).filter(|s| !s.is_empty()) {
            let (range_parts, is_raw) = collect_selector_parts(sel);
            ensure!(
                range_parts.is_empty(),
                "selector '{sel}' did not match any lines in file (total_lines=0)"
            );
            return Ok((Vec::new(), is_raw, None));
        }
        return Ok((Vec::new(), false, None));
    }
    if let Some(sel) = selector.map(str::trim).filter(|s| !s.is_empty()) {
        let (range_parts, _) = collect_selector_parts(sel);
        let (ranges, is_raw) = parse_line_ranges(sel, total_lines)?;
        let capped_notice = (range_parts.is_empty() && total_lines > DEFAULT_TEXT_LINE_LIMIT)
            .then(|| default_cap_notice(total_lines));
        return Ok((ranges, is_raw, capped_notice));
    }
    if start_line.is_some() || end_line.is_some() {
        let s = start_line.unwrap_or(1).max(1).min(total_lines);
        let e = end_line.unwrap_or(total_lines).max(s).min(total_lines);
        return Ok((vec![(s, e)], false, None));
    }
    if total_lines > DEFAULT_TEXT_LINE_LIMIT {
        return Ok((
            vec![(1, DEFAULT_TEXT_LINE_LIMIT)],
            false,
            Some(default_cap_notice(total_lines)),
        ));
    }
    Ok((vec![(1, total_lines)], false, None))
}

/// Parse comma-separated ranges & tail specs (`N`, `N-M`, `-N`) plus optional `:raw` modifier.
pub fn parse_line_ranges(raw_sel: &str, total_lines: usize) -> Result<(Vec<(usize, usize)>, bool)> {
    let (range_parts, is_raw) = collect_selector_parts(raw_sel);
    if range_parts.is_empty() {
        return Ok((vec![(1, total_lines.min(DEFAULT_TEXT_LINE_LIMIT))], is_raw));
    }

    let joined = range_parts.join(",");
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for chunk in joined.split(',') {
        let part = chunk.trim();
        if part.is_empty() {
            continue;
        }
        if let Some(tail_str) = part.strip_prefix('-') {
            let count: usize = tail_str
                .parse()
                .with_context(|| format!("invalid tail selector '{part}'"))?;
            ensure!(count > 0, "tail count must be >= 1 in '{part}'");
            let start = total_lines.saturating_sub(count).saturating_add(1).max(1);
            ranges.push((start, total_lines));
        } else if let Some((a, b)) = part.split_once('-') {
            let s: usize = a
                .trim()
                .parse()
                .with_context(|| format!("invalid range start in '{part}'"))?;
            let e: usize = b
                .trim()
                .parse()
                .with_context(|| format!("invalid range end in '{part}'"))?;
            ensure!(s >= 1 && e >= s, "invalid line range '{part}' (expected 1 <= start <= end)");
            if s <= total_lines {
                ranges.push((s, e.min(total_lines)));
            }
        } else {
            let line: usize = part
                .parse()
                .with_context(|| format!("invalid line number '{part}'"))?;
            ensure!(line >= 1, "line number must be >= 1 in '{part}'");
            if line <= total_lines {
                ranges.push((line, line));
            }
        }
    }
    ensure!(
        !ranges.is_empty(),
        "selector '{raw_sel}' did not match any lines in file (total_lines={total_lines})"
    );

    // Sort and merge overlapping/touching ranges cleanly.
    ranges.sort_by_key(|r| r.0);
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (s, e) in ranges {
        if let Some(last) = merged.last_mut()
            && s <= last.1 + 1
        {
            last.1 = last.1.max(e);
        } else {
            merged.push((s, e));
        }
    }
    Ok((merged, is_raw))
}

fn peek_magic(path: &Path) -> Result<Vec<u8>> {
    let mut f = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut buf = vec![0u8; 32];
    let n = f.read(&mut buf)?;
    buf.truncate(n);
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    fn pdf_fixture(page_contents: &[&str], title: Option<&str>) -> Vec<u8> {
        let font_id = 3 + page_contents.len() * 2;
        let info_id = title.map(|_| font_id + 1);
        let mut objects = Vec::with_capacity(font_id + usize::from(info_id.is_some()));
        objects.push("<< /Type /Catalog /Pages 2 0 R >>".to_string());

        let kids = (0..page_contents.len())
            .map(|index| format!("{} 0 R", 3 + index * 2))
            .collect::<Vec<_>>()
            .join(" ");
        objects.push(format!(
            "<< /Type /Pages /Kids [{kids}] /Count {} >>",
            page_contents.len()
        ));

        for (index, content) in page_contents.iter().enumerate() {
            let content_id = 4 + index * 2;
            objects.push(format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 \
                 {font_id} 0 R >> >> /Contents {content_id} 0 R >>"
            ));
            objects.push(format!(
                "<< /Length {} >>\nstream\n{content}\nendstream",
                content.len()
            ));
        }

        objects.push(
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>"
                .to_string(),
        );
        if let Some(title) = title {
            objects.push(format!("<< /Title ({title}) >>"));
        }

        let mut pdf = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::with_capacity(objects.len());
        for (index, object) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.extend_from_slice(format!("{} 0 obj\n{object}\nendobj\n", index + 1).as_bytes());
        }

        let xref_offset = pdf.len();
        pdf.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
        );
        for offset in offsets {
            pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
        }
        let info = info_id.map_or_default(|id| format!(" /Info {id} 0 R"));
        pdf.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R{info} >>\nstartxref\n{xref_offset}\n%%EOF\n",
                objects.len() + 1
            )
            .as_bytes(),
        );
        pdf
    }

    fn base_input(root: PathBuf, file: &str) -> SmartReadInput {
        SmartReadInput {
            root,
            file: Some(PathBuf::from(file)),
            selector: None,
            start_line: None,
            end_line: None,
            hashline: None,
            json_query: None,
            sqlite_query: None,
            archive_member: None,
            pages: None,
            limit: None,
            force: None,
            diff_only: None,
            ledger_action: None,
            redact_secrets: None,
        }
    }

    #[test]
    fn multi_range_tail_hashline_and_ledger_dedup_diff() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let lines: Vec<String> = (1..=40).map(|i| format!("let line_{i} = {i};")).collect();
        fs::write(root.join("sample.rs"), lines.join("\n"))?;

        let ledger = ReadLedger::new();
        let store = EditStore::new();

        let mut inp = base_input(root.clone(), "sample.rs");
        inp.selector = Some("1-3,10-12,-2".into());
        let r1 = execute(inp, Some(&ledger), Some(&store))?;
        assert!(r1.starts_with("[sample.rs#"), "{r1}");
        assert!(r1.contains("1:let line_1 = 1;"));
        assert!(r1.contains("10:let line_10 = 10;"));
        assert!(r1.contains("40:let line_40 = 40;"));

        // Identical re-read hits UNCHANGED capsule
        let mut inp2 = base_input(root.clone(), "sample.rs");
        inp2.selector = Some("1-3,10-12,-2".into());
        let r2 = execute(inp2, Some(&ledger), Some(&store))?;
        assert!(r2.contains("[UNCHANGED] sample.rs"), "{r2}");

        // Small edit triggers delta diff on full read
        let r_full = execute(base_input(root.clone(), "sample.rs"), Some(&ledger), Some(&store))?;
        assert!(r_full.contains("1:let line_1 = 1;"));
        let mut lines2 = lines.clone();
        lines2[15] = "let line_16 = 9999;".into();
        fs::write(root.join("sample.rs"), lines2.join("\n"))?;
        let r_delta = execute(base_input(root.clone(), "sample.rs"), Some(&ledger), Some(&store))?;
        assert!(r_delta.contains("[UPDATED DIFF] sample.rs"), "{r_delta}");
        assert!(r_delta.contains("+16:let line_16 = 9999;"), "{r_delta}");
        Ok(())
    }

    #[test]
    fn json_and_jsonl_jaq_queries() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        fs::write(
            root.join("pkg.json"),
            r#"{"name":"demo","deps":{"a":"1.0","b":"2.0"}}"#,
        )?;
        fs::write(
            root.join("events.jsonl"),
            "{\"id\":1,\"ok\":true}\n{\"id\":2,\"ok\":false}\n",
        )?;

        let mut inp = base_input(root.clone(), "pkg.json");
        inp.json_query = Some(".deps | keys".into());
        let out = execute(inp, None, None)?;
        let val: Value = serde_json::from_str(&out)?;
        assert_eq!(val, json!(["a", "b"]));

        let mut inp2 = base_input(root.clone(), "events.jsonl");
        inp2.json_query = Some("select(.ok == false) | .id".into());
        let out2 = execute(inp2, None, None)?;
        let val2: Value = serde_json::from_str(&out2)?;
        assert_eq!(val2, json!(2));
        Ok(())
    }

    #[test]
    fn sqlite_readonly_schema_select_and_write_guard() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let db_path = root.join("app.sqlite");
        {
            let conn = Connection::open(&db_path)?;
            conn.execute_batch(
                "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT);
                 INSERT INTO users (name) VALUES ('alice'), ('bob');",
            )?;
        }

        // Schema inspection
        let schema_out = execute(base_input(root.clone(), "app.sqlite"), None, None)?;
        let schema_val: Value = serde_json::from_str(&schema_out)?;
        assert_eq!(schema_val["table_count"], 1);
        assert_eq!(schema_val["tables"][0]["name"], "users");
        assert_eq!(schema_val["tables"][0]["rows"], 2);

        // SELECT query
        let mut q = base_input(root.clone(), "app.sqlite");
        q.sqlite_query = Some("SELECT name FROM users ORDER BY id".into());
        let q_out = execute(q, None, None)?;
        let q_val: Value = serde_json::from_str(&q_out)?;
        assert_eq!(q_val["row_count"], 2);
        assert_eq!(q_val["rows"][0]["name"], "alice");

        // Reject DROP TABLE
        let mut bad = base_input(root.clone(), "app.sqlite");
        bad.sqlite_query = Some("DROP TABLE users".into());
        assert!(execute(bad, None, None).is_err());
        Ok(())
    }

    #[test]
    fn zip_pdf_and_ipynb_readers() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;

        // 1. Zip archive
        {
            let zf = File::create(root.join("bundle.zip"))?;
            let mut zw = zip::ZipWriter::new(zf);
            zw.start_file("dir/hello.txt", zip::write::SimpleFileOptions::default())?;
            zw.write_all(b"line one\nline two\nline three\n")?;
            zw.finish()?;
        }
        let list_out = execute(base_input(root.clone(), "bundle.zip"), None, None)?;
        assert!(list_out.contains("dir/hello.txt"), "{list_out}");
        let mut mem = base_input(root.clone(), "bundle.zip");
        mem.archive_member = Some("dir/hello.txt".into());
        mem.selector = Some("2-3".into());
        let mem_out = execute(mem, None, None)?;
        assert!(mem_out.contains("2:line two"), "{mem_out}");
        assert!(!mem_out.contains("1:line one"), "{mem_out}");

        // 2. PDF
        let pdf = pdf_fixture(
            &[
                "BT /F1 12 Tf 72 720 Td (Alpha first page content) Tj ET",
                "BT /F1 12 Tf 72 720 Td (Beta second page content) Tj ET",
            ],
            Some("Spec Doc"),
        );
        fs::write(root.join("spec.pdf"), pdf)?;
        let mut pdf_in = base_input(root.clone(), "spec.pdf");
        pdf_in.pages = Some("2".into());
        let pdf_out = execute(pdf_in, None, None)?;
        assert!(pdf_out.contains("Spec Doc"), "{pdf_out}");
        assert!(pdf_out.contains("Beta second page content"), "{pdf_out}");
        assert!(!pdf_out.contains("Alpha first page content"), "{pdf_out}");

        // 3. Notebook .ipynb
        fs::write(
            root.join("demo.ipynb"),
            r#"{"cells":[{"cell_type":"code","source":["x = 1\n","print(x)"],"metadata":{},"outputs":[]}],"metadata":{},"nbformat":4,"nbformat_minor":5}"#,
        )?;
        let nb_out = execute(base_input(root.clone(), "demo.ipynb"), None, None)?;
        assert!(nb_out.contains("# %% [code] cell:0"), "{nb_out}");
        assert!(nb_out.contains("print(x)"), "{nb_out}");
        Ok(())
    }

    #[test]
    fn raw_read_trailing_newline_and_eof_bounds() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;

        // 1. Trailing newline in `:raw` returns exact content with no phantom extra newline,
        //    and line index 3 fails with explicit `total_lines=2`.
        fs::write(root.join("nl.txt"), "alpha\nbeta\n")?;
        let mut raw_full = base_input(root.clone(), "nl.txt");
        raw_full.selector = Some(":raw".into());
        assert_eq!(execute(raw_full, None, None)?, "alpha\nbeta\n");

        let mut line3 = base_input(root.clone(), "nl.txt");
        line3.selector = Some("3:raw".into());
        let err3 = execute(line3, None, None).expect_err("line 3 must fail when total_lines=2");
        assert!(err3.to_string().contains("total_lines=2"), "{err3:#}");

        let mut past_eof = base_input(root.clone(), "nl.txt");
        past_eof.selector = Some("10-20:raw".into());
        let err_eof = execute(past_eof, None, None).expect_err("range past EOF must fail");
        assert!(err_eof.to_string().contains("total_lines=2"), "{err_eof:#}");

        // Default hashline mode still keeps `split('\n')` numbering for `omp-edit` compatibility.
        let hl_out = execute(base_input(root.clone(), "nl.txt"), None, None)?;
        assert!(hl_out.contains("(3 lines)"), "{hl_out}");
        assert!(hl_out.contains("2:beta"), "{hl_out}");

        // 2. File without trailing newline preserves absence of trailing newline.
        fs::write(root.join("no_nl.txt"), "alpha\nbeta")?;
        let mut raw_no_nl = base_input(root.clone(), "no_nl.txt");
        raw_no_nl.selector = Some(":raw".into());
        assert_eq!(execute(raw_no_nl, None, None)?, "alpha\nbeta");

        // 3. Empty file rejects explicit range selectors but allows bare `:raw`.
        fs::write(root.join("empty.txt"), "")?;
        let mut empty_raw = base_input(root.clone(), "empty.txt");
        empty_raw.selector = Some(":raw".into());
        assert_eq!(execute(empty_raw, None, None)?, "");

        let mut empty_range = base_input(root.clone(), "empty.txt");
        empty_range.selector = Some("1-5:raw".into());
        let err_empty = execute(empty_range, None, None).expect_err("range on empty file must fail");
        assert!(err_empty.to_string().contains("total_lines=0"), "{err_empty:#}");

        // 4. Disjoint `:raw` ranges emit no `...` elision separator.
        fs::write(root.join("three.txt"), "a\nb\nc\n")?;
        let mut disjoint = base_input(root.clone(), "three.txt");
        disjoint.selector = Some("1-1,3-3:raw".into());
        assert_eq!(execute(disjoint, None, None)?, "a\nc\n");

        // 5. Notebook ReadLedger view_key distinguishes `hashline=false` vs `:raw`.
        fs::write(
            root.join("nb.ipynb"),
            r#"{"cells":[{"cell_type":"code","source":["x = 1"],"metadata":{},"outputs":[]}],"metadata":{},"nbformat":4,"nbformat_minor":5}"#,
        )?;
        let ledger = ReadLedger::new();
        let mut nb_num = base_input(root.clone(), "nb.ipynb");
        nb_num.hashline = Some(false);
        let nb_num_out = execute(nb_num, Some(&ledger), None)?;
        assert!(nb_num_out.contains("1:# %% [code] cell:0"), "{nb_num_out}");

        let mut nb_raw = base_input(root.clone(), "nb.ipynb");
        nb_raw.selector = Some(":raw".into());
        let nb_raw_out = execute(nb_raw, Some(&ledger), None)?;
        assert!(!nb_raw_out.contains("[UNCHANGED]"), "{nb_raw_out}");
        assert!(!nb_raw_out.starts_with("1:"), "{nb_raw_out}");
        assert!(nb_raw_out.contains("# %% [code] cell:0"), "{nb_raw_out}");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn sqlite_readonly_wal_in_readonly_dir_falls_back_to_immutable() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        struct RestorePermsGuard {
            dir: PathBuf,
            file: PathBuf,
        }
        impl Drop for RestorePermsGuard {
            fn drop(&mut self) {
                let _ = fs::set_permissions(&self.dir, fs::Permissions::from_mode(0o755));
                let _ = fs::set_permissions(&self.file, fs::Permissions::from_mode(0o644));
            }
        }

        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let ro_dir = root.join("ro_dir");
        fs::create_dir_all(&ro_dir)?;
        let db_path = ro_dir.join("wal.sqlite");
        {
            let conn = Connection::open(&db_path)?;
            conn.execute_batch(
                "PRAGMA journal_mode = WAL;
                 CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT);
                 INSERT INTO items (label) VALUES ('wal_ok');
                 PRAGMA wal_checkpoint(TRUNCATE);",
            )?;
        }
        let _ = fs::remove_file(ro_dir.join("wal.sqlite-wal"));
        let _ = fs::remove_file(ro_dir.join("wal.sqlite-shm"));

        let _guard = RestorePermsGuard {
            dir: ro_dir.clone(),
            file: db_path.clone(),
        };
        fs::set_permissions(&db_path, fs::Permissions::from_mode(0o444))?;
        fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o555))?;

        let schema_out = execute(base_input(root.clone(), "ro_dir/wal.sqlite"), None, None)?;
        let schema_val: Value = serde_json::from_str(&schema_out)?;
        assert_eq!(schema_val["table_count"], 1);
        assert_eq!(schema_val["tables"][0]["name"], "items");
        assert_eq!(schema_val["tables"][0]["rows"], 1);

        let mut q = base_input(root, "ro_dir/wal.sqlite");
        q.sqlite_query = Some("SELECT label FROM items".into());
        let q_out = execute(q, None, None)?;
        let q_val: Value = serde_json::from_str(&q_out)?;
        assert_eq!(q_val["row_count"], 1);
        assert_eq!(q_val["rows"][0]["label"], "wal_ok");
        Ok(())
    }

    #[test]
    fn streams_ranged_and_tail_slices_from_large_files_over_4mib() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let big_path = root.join("huge.jsonl");
        {
            use std::io::Write as _;
            let mut f = File::create(&big_path)?;
            let pad = "x".repeat(1024);
            for idx in 1..=4500 {
                writeln!(f, "{{\"line\":{idx},\"pad\":\"{pad}\"}}")?;
            }
        }
        assert!(fs::metadata(&big_path)?.len() > MAX_READ_BYTES);

        // Unranged full read still refuses with actionable guidance.
        let full_err = execute(base_input(root.clone(), "huge.jsonl"), None, None)
            .unwrap_err()
            .to_string();
        assert!(full_err.contains("selector"), "{full_err}");

        // Forward range streams lines 1..=2 cleanly.
        let mut fwd = base_input(root.clone(), "huge.jsonl");
        fwd.start_line = Some(1);
        fwd.end_line = Some(2);
        let fwd_out = execute(fwd, None, None)?;
        assert!(fwd_out.contains("streamed slice"), "{fwd_out}");
        assert!(fwd_out.contains("\"line\":1"), "{fwd_out}");
        assert!(fwd_out.contains("\"line\":2"), "{fwd_out}");
        assert!(!fwd_out.contains("\"line\":3"), "{fwd_out}");

        // Tail selector streams last 2 lines cleanly.
        let mut tail = base_input(root, "huge.jsonl");
        tail.selector = Some("-2".into());
        let tail_out = execute(tail, None, None)?;
        assert!(tail_out.contains("4499:"), "{tail_out}");
        assert!(tail_out.contains("4500:"), "{tail_out}");
        assert!(!tail_out.contains("4498:"), "{tail_out}");
        Ok(())
    }

    #[test]
    fn jaq_errors_are_human_readable() {
        let parse_err = run_json_query("a.json", "{}", "keys; (", 10)
            .unwrap_err()
            .to_string();
        assert!(!parse_err.contains("File {"), "{parse_err}");

        let compile_err = run_json_query("a.json", "{}", "nonexistent_filter_xyz", 10)
            .unwrap_err()
            .to_string();
        assert!(!compile_err.contains("File {"), "{compile_err}");
        assert!(compile_err.contains("nonexistent_filter_xyz"), "{compile_err}");

        let eval_err = run_json_query("a.json", "{}", ".missing[]", 10)
            .unwrap_err()
            .to_string();
        assert!(!eval_err.contains("Exn("), "{eval_err}");
        assert!(!eval_err.contains("TStr("), "{eval_err}");
        assert!(eval_err.contains("Cannot iterate over null"), "{eval_err}");
    }

    #[test]
    fn allows_reading_own_spill_log_but_blocks_other_outside_paths() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("repo");
        let spills = tmp.path().join("spills");
        let outside = tmp.path().join("secret");
        fs::create_dir_all(&root)?;
        fs::create_dir_all(&spills)?;
        fs::create_dir_all(&outside)?;
        let root = root.canonicalize()?;

        let spill_log = spills.join("1798325477383-shell.log");
        fs::write(&spill_log, "line 1\nline 2\n")?;
        let outside_txt = outside.join("notes.log");
        fs::write(&outside_txt, "private\n")?;

        let (resolved, _) =
            resolve_readable_file_with_spills_dir(&root, &spill_log, Some(&spills))?;
        assert_eq!(resolved, spill_log.canonicalize()?);

        // Relative traversal to the spill dir also resolves cleanly.
        let rel_spill = PathBuf::from("../spills/1798325477383-shell.log");
        let (resolved_rel, _) =
            resolve_readable_file_with_spills_dir(&root, &rel_spill, Some(&spills))?;
        assert_eq!(resolved_rel, spill_log.canonicalize()?);

        // Arbitrary outside `.log` files remain strictly blocked.
        let err = resolve_readable_file_with_spills_dir(&root, &outside_txt, Some(&spills))
            .unwrap_err()
            .to_string();
        assert!(err.contains("escapes project root"), "{err}");
        Ok(())
    }

    #[test]
    fn smart_read_attaches_pitfall_hint_once_and_skips_raw_mode() -> Result<()> {
        let _guard = crate::memory::MEMORY_ENV_LOCK.lock().unwrap();
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("repo");
        fs::create_dir_all(root.join("src"))?;
        fs::write(root.join("src/tricky.rs"), "pub fn tricky() -> i32 { 1 }\n")?;
        let root = root.canonicalize()?;
        let mem_db = tmp.path().join("sr_mem.sqlite");
        unsafe {
            std::env::set_var("OMP_MEMORY_DB", &mem_db);
        }

        crate::memory::execute(crate::memory::MemoryInput {
            action: "retain".into(),
            root: Some(root.clone()),
            title: Some("Tricky Lock Order".into()),
            content: Some("Acquire lock A before lock B.".into()),
            kind: Some("pitfall".into()),
            files: Some(vec!["src/tricky.rs".into()]),
            importance: Some(0.9),
            ..Default::default()
        })?;

        let ledger = ReadLedger::new();
        let first = execute(
            SmartReadInput {
                root: root.clone(),
                file: Some(PathBuf::from("src/tricky.rs")),
                selector: None,
                start_line: None,
                end_line: None,
                hashline: Some(true),
                json_query: None,
                sqlite_query: None,
                archive_member: None,
                pages: None,
                limit: None,
                force: None,
                diff_only: None,
                ledger_action: None,
                redact_secrets: None,
            },
            Some(&ledger),
            None,
        )?;
        assert!(
            first.contains("[omp-memory pitfall #"),
            "first read should attach pitfall hint: {first}"
        );
        assert!(first.contains("Tricky Lock Order"), "{first}");

        // Second identical read hits ReadLedger UNCHANGED capsule without repeating hint.
        let second = execute(
            SmartReadInput {
                root: root.clone(),
                file: Some(PathBuf::from("src/tricky.rs")),
                selector: None,
                start_line: None,
                end_line: None,
                hashline: Some(true),
                json_query: None,
                sqlite_query: None,
                archive_member: None,
                pages: None,
                limit: None,
                force: None,
                diff_only: None,
                ledger_action: None,
                redact_secrets: None,
            },
            Some(&ledger),
            None,
        )?;
        assert!(second.contains("UNCHANGED"), "{second}");
        assert!(!second.contains("[omp-memory pitfall"), "{second}");

        // `:raw` mode never appends extra hint lines.
        let raw = execute(
            SmartReadInput {
                root,
                file: Some(PathBuf::from("src/tricky.rs")),
                selector: Some("1-1:raw".into()),
                start_line: None,
                end_line: None,
                hashline: Some(false),
                json_query: None,
                sqlite_query: None,
                archive_member: None,
                pages: None,
                limit: None,
                force: Some(true),
                diff_only: None,
                ledger_action: None,
                redact_secrets: None,
            },
            Some(&ledger),
            None,
        )?;
        assert_eq!(raw, "pub fn tricky() -> i32 { 1 }\n");

        unsafe {
            std::env::remove_var("OMP_MEMORY_DB");
        }
        Ok(())
    }

    #[test]
    fn smart_read_redacts_secrets_isolates_ledger_and_protects_edit_store() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        fs::write(
            root.join(".env"),
            "PORT=8080\nAPI_KEY=super_secret_token_999\n",
        )?;

        let ledger = ReadLedger::new();
        let store = EditStore::new();

        // Default read redacts `.env`, does not register in EditStore, and emits notice.
        let redacted = execute(base_input(root.clone(), ".env"), Some(&ledger), Some(&store))?;
        assert!(redacted.contains("[.env#REDACTED]"), "{redacted}");
        assert!(redacted.contains("PORT=8080"), "{redacted}");
        assert!(redacted.contains("API_KEY=[REDACTED:22chars]"), "{redacted}");
        assert!(!redacted.contains("super_secret_token_999"), "{redacted}");
        assert!(redacted.contains("[omp-redact:"), "{redacted}");
        assert!(
            store
                .head_hash(&Location::Disk(root.join(".env")))
                .is_none(),
            "EditStore must not record redacted content"
        );

        // Explicit `redact_secrets: false` bypasses the redacted ReadLedger view_key and returns raw value.
        let mut raw_in = base_input(root.clone(), ".env");
        raw_in.redact_secrets = Some(false);
        let raw_out = execute(raw_in, Some(&ledger), Some(&store))?;
        assert!(raw_out.contains("API_KEY=super_secret_token_999"), "{raw_out}");
        assert!(!raw_out.contains("[omp-redact:"), "{raw_out}");
        assert!(
            store
                .head_hash(&Location::Disk(root.join(".env")))
                .is_some(),
            "raw read may register EditStore tag"
        );

        // Large code file (>300 lines) includes code_summary/code_outline structure tip.
        let big = (1..=320)
            .map(|i| format!("pub fn f_{i}() -> usize {{ {i} }}"))
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(root.join("big.rs"), big)?;
        let big_out = execute(base_input(root, "big.rs"), None, None)?;
        assert!(
            big_out.contains("tip: use code_summary or code_outline for full structure"),
            "{big_out}"
        );
        Ok(())
    }
}
