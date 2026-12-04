//! Atomic multi-file / multi-hunk text editing with CRLF preservation,
//! ±50-line drift auto-recovery, `omp-diff` unified diff previews, and optional
//! post-edit verification powered by `omp-shell` + `omp-shell::minimizer`.

use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use rmcp::schemars::{self, JsonSchema};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    diff_util::{preserve_line_endings, unified_diff, write_atomic},
    path_guard::{
        display_relative, read_utf8_file, resolve_creatable_path_in_root, resolve_file_in_root,
        resolve_root,
    },
    shell::{self, ShellInput, ShellPool},
};

const MAX_FILES_PER_BATCH: usize = 50;
const MAX_READ_BYTES: u64 = 4 * 1024 * 1024;
const DRIFT_RECOVERY_LINES: usize = 50;

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct EditHunk {
    /// Exact literal text to find and replace (must be non-empty).
    pub target: String,
    /// Replacement text (may be empty to delete `target`).
    pub replacement: String,
    /// Optional 1-based inclusive start line to disambiguate duplicate targets.
    pub start_line: Option<usize>,
    /// Optional 1-based inclusive end line to disambiguate duplicate targets.
    pub end_line: Option<usize>,
    /// Replace every non-overlapping occurrence in scope (default: false).
    pub replace_all: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct FileEditSpec {
    /// Project-relative (or in-root) target file path.
    pub path: PathBuf,
    /// Ordered literal hunks applied sequentially to an existing file (mutually exclusive with `create`).
    pub hunks: Option<Vec<EditHunk>>,
    /// Full text content for creating a new file or replacing an existing file when `overwrite: true`.
    pub create: Option<String>,
    /// Allow replacing an existing file when `create` is provided (default: false).
    pub overwrite: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct BatchEditInput {
    /// Absolute project root directory.
    pub root: PathBuf,
    /// 1..=50 per-file edit specifications (`create` XOR `hunks`).
    pub edits: Vec<FileEditSpec>,
    /// Validate and preview without touching disk (default: false).
    pub dry_run: Option<bool>,
    /// Write valid files and report per-file errors instead of all-or-nothing rollback (default: false).
    pub best_effort: Option<bool>,
    /// Include unified diffs in the response (defaults to `true` when `dry_run: true`, else `false`).
    pub diff: Option<bool>,
    /// Optional shell verification command executed via `omp-shell` after successful writes.
    pub verify: Option<String>,
    /// Verification command timeout in seconds (default: 60, clamped 1..=150).
    pub verify_timeout_sec: Option<u64>,
}

struct StagedFile {
    abs_path: PathBuf,
    display: String,
    before: String,
    after: String,
    created: bool,
    hunks_applied: usize,
    notes: Vec<String>,
}

enum StageOutcome {
    Ready(StagedFile),
    Failed { display: String, error: String },
}

/// Validate, stage, and apply multi-file atomic text edits with optional post-edit verification.
pub async fn execute(shell_pool: &ShellPool, input: BatchEditInput) -> Result<Value> {
    let root = resolve_root(&input.root)?;
    ensure!(
        !input.edits.is_empty() && input.edits.len() <= MAX_FILES_PER_BATCH,
        "edits must contain between 1 and {MAX_FILES_PER_BATCH} entries"
    );

    let dry_run = input.dry_run.unwrap_or(false);
    let best_effort = input.best_effort.unwrap_or(false);
    let include_diff = input.diff.unwrap_or(dry_run);

    let mut seen_paths = HashSet::new();
    let mut outcomes = Vec::with_capacity(input.edits.len());

    for spec in &input.edits {
        match stage_one(&root, spec, &mut seen_paths) {
            Ok(staged) => outcomes.push(StageOutcome::Ready(staged)),
            Err(err) => {
                let display = spec.path.to_string_lossy().replace('\\', "/");
                outcomes.push(StageOutcome::Failed {
                    display,
                    error: format!("{err:#}"),
                });
            }
        }
    }

    let failed: Vec<(&str, &str)> = outcomes
        .iter()
        .filter_map(|o| match o {
            StageOutcome::Failed { display, error } => Some((display.as_str(), error.as_str())),
            StageOutcome::Ready(_) => None,
        })
        .collect();

    if !failed.is_empty() && !best_effort {
        let details = failed
            .iter()
            .map(|(p, e)| format!("- {p}: {e}"))
            .collect::<Vec<_>>()
            .join("\n");
        bail!(
            "batch_edit aborted without modifying any files ({} file(s) failed validation):\n{details}",
            failed.len()
        );
    }

    let mut results = Vec::with_capacity(outcomes.len());
    let mut files_changed = 0usize;
    let mut files_failed = 0usize;

    for outcome in outcomes {
        match outcome {
            StageOutcome::Failed { display, error } => {
                files_failed += 1;
                results.push(json!({
                    "path": display,
                    "status": "error",
                    "error": error,
                }));
            }
            StageOutcome::Ready(staged) => {
                let changed = staged.created || staged.before != staged.after;
                if !dry_run && changed {
                    if let Some(parent) = staged.abs_path.parent()
                        && !parent.exists()
                    {
                        fs::create_dir_all(parent).with_context(|| {
                            format!("create parent directory {}", parent.display())
                        })?;
                    }
                    write_atomic(&staged.abs_path, staged.after.as_bytes())?;
                }
                if changed {
                    files_changed += 1;
                }
                let status = if !changed {
                    "unchanged"
                } else if dry_run {
                    "dry_run"
                } else if staged.created {
                    "created"
                } else {
                    "updated"
                };
                let mut entry = json!({
                    "path": staged.display,
                    "status": status,
                    "created": staged.created,
                    "hunks_applied": staged.hunks_applied,
                });
                if !staged.notes.is_empty() {
                    entry["notes"] = json!(staged.notes);
                }
                if include_diff && changed {
                    entry["diff"] = json!(unified_diff(&staged.display, &staged.before, &staged.after));
                }
                results.push(entry);
            }
        }
    }

    let mut payload = json!({
        "dry_run": dry_run,
        "best_effort": best_effort,
        "files_changed": files_changed,
        "files_failed": files_failed,
        "results": results,
    });

    if !dry_run
        && files_changed > 0
        && files_failed == 0
        && let Some(cmd) = input
            .verify
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        let timeout_sec = input.verify_timeout_sec.unwrap_or(60).clamp(1, 150);
        let verify_res = shell::execute(
            shell_pool,
            ShellInput {
                action: Some("run".into()),
                root: root.clone(),
                command: Some(cmd.to_owned()),
                commands: None,
                session_id: Some("batch-edit-verify".into()),
                cwd: None,
                env: None,
                timeout_sec: Some(timeout_sec),
                minimize: Some(true),
                max_bytes: Some(4_000),
                allow_destructive: Some(false),
                track_changes: Some(false),
            },
        )
        .await;

        payload["verify"] = match verify_res {
            Ok(sh) => {
                let mut v = json!({
                    "command": cmd,
                    "exit_code": sh["exit_code"],
                    "timed_out": sh["timed_out"],
                    "minimized_filter": sh["minimized_filter"],
                    "output": sh["output"],
                });
                if let Some(spill) = sh.get("spill_path") {
                    v["spill_path"] = spill.clone();
                }
                v
            }
            Err(err) => json!({
                "command": cmd,
                "exit_code": Value::Null,
                "error": format!("{err:#}"),
            }),
        };
    }

    Ok(payload)
}

fn stage_one(
    root: &Path,
    spec: &FileEditSpec,
    seen_paths: &mut HashSet<PathBuf>,
) -> Result<StagedFile> {
    let has_create = spec.create.is_some();
    let has_hunks = spec.hunks.is_some();
    ensure!(
        has_create ^ has_hunks,
        "each edit entry must provide either `create` or `hunks` (not both)"
    );

    if let Some(ref content) = spec.create {
        ensure!(
            !content.as_bytes().contains(&0),
            "refusing to write NUL byte in UTF-8 text file"
        );
        let abs = resolve_creatable_path_in_root(root, &spec.path)?;
        ensure!(
            seen_paths.insert(abs.clone()),
            "duplicate file path in batch: {}",
            display_relative(root, &abs)
        );
        let display = display_relative(root, &abs);
        if abs.is_dir() {
            bail!("target path is a directory: {display}");
        }
        let existed = abs.exists();
        if existed && !spec.overwrite.unwrap_or(false) {
            bail!("file already exists: {display} (pass `overwrite: true` to replace)");
        }
        let before = if existed {
            read_utf8_file(&abs, MAX_READ_BYTES)?
        } else {
            String::new()
        };
        return Ok(StagedFile {
            abs_path: abs,
            display,
            before,
            after: content.clone(),
            created: !existed,
            hunks_applied: 0,
            notes: Vec::new(),
        });
    }

    let hunks = spec.hunks.as_deref().unwrap_or(&[]);
    ensure!(!hunks.is_empty(), "`hunks` must contain at least one hunk");

    let abs = resolve_file_in_root(root, &spec.path)?;
    ensure!(
        seen_paths.insert(abs.clone()),
        "duplicate file path in batch: {}",
        display_relative(root, &abs)
    );
    let display = display_relative(root, &abs);
    let original = read_utf8_file(&abs, MAX_READ_BYTES)?;
    let mut working = original.replace("\r\n", "\n");
    let mut notes = Vec::new();

    for (idx, hunk) in hunks.iter().enumerate() {
        let hunk_no = idx + 1;
        ensure!(
            !hunk.target.is_empty(),
            "hunk #{hunk_no} has an empty `target`"
        );
        let target = hunk.target.replace("\r\n", "\n");
        let replacement = hunk.replacement.replace("\r\n", "\n");
        let replace_all = hunk.replace_all.unwrap_or(false);

        if hunk.start_line.is_some() || hunk.end_line.is_some() {
            let spans = line_byte_spans(&working);
            let total_lines = spans.len().max(1);
            let s = hunk.start_line.unwrap_or(1);
            let e = hunk.end_line.unwrap_or(total_lines);
            ensure!(s >= 1, "hunk #{hunk_no}: start_line must be >= 1");
            ensure!(e >= 1, "hunk #{hunk_no}: end_line must be >= 1");
            ensure!(
                s <= e,
                "hunk #{hunk_no}: start_line ({s}) exceeds end_line ({e})"
            );

            let (lo, hi) = if spans.is_empty() {
                (0, 0)
            } else {
                let s_idx = s.min(spans.len()) - 1;
                let e_idx = e.min(spans.len()) - 1;
                (spans[s_idx].0, spans[e_idx].1)
            };
            let local_matches: Vec<usize> = find_matches(&working[lo..hi], &target)
                .into_iter()
                .map(|rel| lo + rel)
                .collect();

            if local_matches.is_empty() {
                let all = find_matches(&working, &target);
                if !replace_all && all.len() == 1 {
                    let actual_line = byte_to_1based_line(&working, all[0]);
                    let within_drift = actual_line.saturating_add(DRIFT_RECOVERY_LINES) >= s
                        && actual_line <= e.saturating_add(DRIFT_RECOVERY_LINES);
                    if within_drift {
                        working.replace_range(all[0]..all[0] + target.len(), &replacement);
                        notes.push(format!(
                            "hunk #{hunk_no}: auto-recovered unique target drifted to line {actual_line} (requested L{s}-L{e})"
                        ));
                        continue;
                    }
                }
                if all.is_empty() {
                    bail!("hunk #{hunk_no}: target text not found in {display}");
                }
                let lines = format_match_lines(&working, &all);
                bail!(
                    "hunk #{hunk_no}: target text not found in L{s}-L{e} of {display} (found at line(s) {lines})"
                );
            }

            if replace_all {
                working = apply_offsets(&working, &local_matches, target.len(), &replacement);
            } else if local_matches.len() > 1 {
                let lines = format_match_lines(&working, &local_matches);
                bail!(
                    "hunk #{hunk_no}: target matched {} times in L{s}-L{e} of {display} (lines {lines}); provide more context or set `replace_all: true`",
                    local_matches.len()
                );
            } else {
                let pos = local_matches[0];
                working.replace_range(pos..pos + target.len(), &replacement);
            }
        } else {
            let all = find_matches(&working, &target);
            if all.is_empty() {
                bail!("hunk #{hunk_no}: target text not found in {display}");
            }
            if replace_all {
                working = apply_offsets(&working, &all, target.len(), &replacement);
            } else if all.len() > 1 {
                let lines = format_match_lines(&working, &all);
                bail!(
                    "hunk #{hunk_no}: target matched {} times in {display} (lines {lines}); pass `start_line`/`end_line`, more surrounding context, or `replace_all: true`",
                    all.len()
                );
            } else {
                let pos = all[0];
                working.replace_range(pos..pos + target.len(), &replacement);
            }
        }
    }

    let after = preserve_line_endings(&original, working);
    Ok(StagedFile {
        abs_path: abs,
        display,
        before: original,
        after,
        created: false,
        hunks_applied: hunks.len(),
        notes,
    })
}

fn find_matches(haystack: &str, needle: &str) -> Vec<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut offset = 0;
    while offset <= haystack.len() - needle.len() {
        let Some(rel) = haystack[offset..].find(needle) else {
            break;
        };
        let pos = offset + rel;
        out.push(pos);
        offset = pos + needle.len();
    }
    out
}

fn apply_offsets(source: &str, offsets: &[usize], needle_len: usize, replacement: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let mut cursor = 0;
    for &pos in offsets {
        out.push_str(&source[cursor..pos]);
        out.push_str(replacement);
        cursor = pos + needle_len;
    }
    out.push_str(&source[cursor..]);
    out
}

fn line_byte_spans(text: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut start = 0;
    for chunk in text.split_inclusive('\n') {
        let end = start + chunk.len();
        spans.push((start, end));
        start = end;
    }
    if spans.is_empty() && !text.is_empty() {
        spans.push((0, text.len()));
    }
    spans
}

fn byte_to_1based_line(text: &str, byte_offset: usize) -> usize {
    let clamped = byte_offset.min(text.len());
    text[..clamped].bytes().filter(|&b| b == b'\n').count() + 1
}

fn format_match_lines(text: &str, offsets: &[usize]) -> String {
    offsets
        .iter()
        .take(8)
        .map(|&pos| byte_to_1based_line(text, pos).to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn atomic_rollback_and_best_effort_behavior() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = resolve_root(tmp.path())?;
        fs::write(root.join("a.txt"), "hello world\n")?;
        fs::write(root.join("b.txt"), "foo bar\n")?;
        let pool = ShellPool::new();

        // All-or-nothing: bad hunk in b.txt must prevent writing a.txt
        let err = execute(
            &pool,
            BatchEditInput {
                root: root.clone(),
                edits: vec![
                    FileEditSpec {
                        path: PathBuf::from("a.txt"),
                        hunks: Some(vec![EditHunk {
                            target: "hello".into(),
                            replacement: "hi".into(),
                            start_line: None,
                            end_line: None,
                            replace_all: None,
                        }]),
                        create: None,
                        overwrite: None,
                    },
                    FileEditSpec {
                        path: PathBuf::from("b.txt"),
                        hunks: Some(vec![EditHunk {
                            target: "missing".into(),
                            replacement: "x".into(),
                            start_line: None,
                            end_line: None,
                            replace_all: None,
                        }]),
                        create: None,
                        overwrite: None,
                    },
                ],
                dry_run: None,
                best_effort: Some(false),
                diff: None,
                verify: None,
                verify_timeout_sec: None,
            },
        )
        .await;
        assert!(err.is_err());
        assert_eq!(fs::read_to_string(root.join("a.txt"))?, "hello world\n");

        // best_effort: writes a.txt while reporting error for b.txt
        let res = execute(
            &pool,
            BatchEditInput {
                root: root.clone(),
                edits: vec![
                    FileEditSpec {
                        path: PathBuf::from("a.txt"),
                        hunks: Some(vec![EditHunk {
                            target: "hello".into(),
                            replacement: "hi".into(),
                            start_line: None,
                            end_line: None,
                            replace_all: None,
                        }]),
                        create: None,
                        overwrite: None,
                    },
                    FileEditSpec {
                        path: PathBuf::from("b.txt"),
                        hunks: Some(vec![EditHunk {
                            target: "missing".into(),
                            replacement: "x".into(),
                            start_line: None,
                            end_line: None,
                            replace_all: None,
                        }]),
                        create: None,
                        overwrite: None,
                    },
                ],
                dry_run: None,
                best_effort: Some(true),
                diff: None,
                verify: None,
                verify_timeout_sec: None,
            },
        )
        .await?;
        assert_eq!(res["files_changed"], 1);
        assert_eq!(res["files_failed"], 1);
        assert_eq!(fs::read_to_string(root.join("a.txt"))?, "hi world\n");
        pool.shutdown_all().await;
        Ok(())
    }

    #[tokio::test]
    async fn create_nested_overwrite_guard_and_dry_run_diff() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = resolve_root(tmp.path())?;
        let pool = ShellPool::new();

        // dry_run does not create dirs or files
        let preview = execute(
            &pool,
            BatchEditInput {
                root: root.clone(),
                edits: vec![FileEditSpec {
                    path: PathBuf::from("nested/dir/hello.md"),
                    hunks: None,
                    create: Some("# Title\n".into()),
                    overwrite: None,
                }],
                dry_run: Some(true),
                best_effort: None,
                diff: None,
                verify: None,
                verify_timeout_sec: None,
            },
        )
        .await?;
        assert_eq!(preview["files_changed"], 1);
        assert!(preview["results"][0]["diff"].as_str().unwrap().contains("+# Title"));
        assert!(!root.join("nested").exists());

        // Real create
        let created = execute(
            &pool,
            BatchEditInput {
                root: root.clone(),
                edits: vec![FileEditSpec {
                    path: PathBuf::from("nested/dir/hello.md"),
                    hunks: None,
                    create: Some("# Title\n".into()),
                    overwrite: None,
                }],
                dry_run: None,
                best_effort: None,
                diff: None,
                verify: None,
                verify_timeout_sec: None,
            },
        )
        .await?;
        assert_eq!(created["results"][0]["status"], "created");
        assert_eq!(fs::read_to_string(root.join("nested/dir/hello.md"))?, "# Title\n");

        // Overwrite guard when overwrite=false
        let dup_err = execute(
            &pool,
            BatchEditInput {
                root: root.clone(),
                edits: vec![FileEditSpec {
                    path: PathBuf::from("nested/dir/hello.md"),
                    hunks: None,
                    create: Some("# New\n".into()),
                    overwrite: Some(false),
                }],
                dry_run: None,
                best_effort: None,
                diff: None,
                verify: None,
                verify_timeout_sec: None,
            },
        )
        .await;
        assert!(dup_err.is_err());

        // Overwrite=true succeeds
        let overwritten = execute(
            &pool,
            BatchEditInput {
                root: root.clone(),
                edits: vec![FileEditSpec {
                    path: PathBuf::from("nested/dir/hello.md"),
                    hunks: None,
                    create: Some("# New\n".into()),
                    overwrite: Some(true),
                }],
                dry_run: None,
                best_effort: None,
                diff: None,
                verify: None,
                verify_timeout_sec: None,
            },
        )
        .await?;
        assert_eq!(overwritten["files_changed"], 1);
        assert_eq!(fs::read_to_string(root.join("nested/dir/hello.md"))?, "# New\n");
        pool.shutdown_all().await;
        Ok(())
    }

    #[tokio::test]
    async fn line_bounds_drift_recovery_replace_all_crlf_and_verify() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = resolve_root(tmp.path())?;
        let mut content = String::new();
        for i in 1..=25 {
            content.push_str(&format!("line {i} dup\r\n"));
        }
        content.push_str("unique_target_line\r\n");
        fs::write(root.join("crlf.txt"), &content)?;

        let pool = ShellPool::new();
        let res = execute(
            &pool,
            BatchEditInput {
                root: root.clone(),
                edits: vec![FileEditSpec {
                    path: PathBuf::from("crlf.txt"),
                    hunks: Some(vec![
                        EditHunk {
                            target: "dup".into(),
                            replacement: "fixed".into(),
                            start_line: Some(1),
                            end_line: Some(2),
                            replace_all: Some(true),
                        },
                        // Drift auto-recovery: unique_target_line is on line 26, requested L1-L5 (within 50)
                        EditHunk {
                            target: "unique_target_line".into(),
                            replacement: "recovered_line".into(),
                            start_line: Some(1),
                            end_line: Some(5),
                            replace_all: None,
                        },
                    ]),
                    create: None,
                    overwrite: None,
                }],
                dry_run: None,
                best_effort: None,
                diff: Some(true),
                verify: Some("echo verify_ok".into()),
                verify_timeout_sec: Some(15),
            },
        )
        .await?;

        assert_eq!(res["files_changed"], 1);
        assert_eq!(res["results"][0]["hunks_applied"], 2);
        assert!(res["results"][0]["notes"][0].as_str().unwrap().contains("auto-recovered"));
        assert_eq!(res["verify"]["exit_code"], 0);
        assert!(res["verify"]["output"].as_str().unwrap().contains("verify_ok"));

        let after = fs::read_to_string(root.join("crlf.txt"))?;
        assert!(after.contains("line 1 fixed\r\nline 2 fixed\r\nline 3 dup\r\n"));
        assert!(after.contains("recovered_line\r\n"));
        pool.shutdown_all().await;
        Ok(())
    }
}
