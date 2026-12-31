//! Atomic multi-file / multi-hunk text editing with CRLF preservation,
//! ±50-line drift auto-recovery, `omp-diff` unified diff previews, and optional
//! post-edit verification powered by `omp-shell` + `omp-shell::minimizer`.

use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use async_trait::async_trait;
use omp_edit::{
    EditError, EditMode, EditResult, FileOp, Location, PathPolicy,
    notebook::{notebook_to_editable_text, serialize_edited_notebook_text},
    session::{ApplyRequest, EditWriter, Session, SessionConfig, WriteRequest, WriteResponse},
    store::EditStore,
    text::{normalize_to_lf, strip_bom},
};
use rmcp::schemars::{self, JsonSchema};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    diff_util::{preserve_line_endings, unified_diff, write_atomic},
    lsp::{self, pool::LspPool},
    path_guard::{
        display_relative, read_utf8_file, resolve_creatable_path_in_root, resolve_file_in_root,
        resolve_in_root, resolve_root,
    },
    read_ledger::ReadLedger,
    shell::{self, ShellInput, ShellPool},
};

const MAX_FILES_PER_BATCH: usize = 50;
const MAX_READ_BYTES: u64 = 4 * 1024 * 1024;
const DRIFT_RECOVERY_LINES: usize = 50;

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[schemars(inline)]
pub struct EditHunk {
    /// Exact literal text to replace.
    #[serde(alias = "old_text", alias = "old", alias = "old_code")]
    pub target: String,
    /// Replacement text.
    #[serde(alias = "new_text", alias = "new", alias = "new_code")]
    pub replacement: String,
    /// Optional 1-based start line.
    pub start_line: Option<usize>,
    /// Optional 1-based end line.
    pub end_line: Option<usize>,
    /// Replace all occurrences (default: false).
    pub replace_all: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[schemars(inline)]
pub struct FileEditSpec {
    /// Relative target file path.
    #[serde(alias = "file")]
    pub path: PathBuf,
    /// Literal hunks (XOR `create`).
    pub hunks: Option<Vec<EditHunk>>,
    /// Full file content to create/overwrite.
    pub create: Option<String>,
    /// Allow overwriting existing file with `create`.
    pub overwrite: Option<bool>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct BatchEditInput {
    /// Absolute project root.
    pub root: PathBuf,
    /// `"hunks"` (default), `"hashline"`, `"replace"`, `"patch"`, `"apply_patch"`, `"sloppy"`.
    #[serde(default)]
    pub mode: Option<String>,
    /// Script/JSON payload for `omp-edit` modes (e.g. `[file#TAG]\nPUT 5.=7:\n+line`).
    #[serde(default)]
    pub payload: Option<String>,
    /// 1..=50 specs (`hunks` mode): `[{path, hunks:[{target,replacement,start_line?,end_line?,replace_all?}] | create, overwrite?}]`.
    #[serde(default)]
    pub edits: Vec<FileEditSpec>,
    /// Allow editing auto-generated files (default: false).
    #[serde(default)]
    pub allow_generated: Option<bool>,
    /// Preview without writing (default: false).
    #[serde(default)]
    pub dry_run: Option<bool>,
    /// Write valid files and report errors (default: false).
    #[serde(default)]
    pub best_effort: Option<bool>,
    /// Include unified diffs.
    #[serde(default)]
    pub diff: Option<bool>,
    /// Post-edit shell verification command.
    #[serde(default)]
    pub verify: Option<String>,
    /// Verify timeout in seconds (1..=150, default: 60).
    #[serde(default)]
    pub verify_timeout_sec: Option<u64>,
    /// Auto-run warm LSP diagnostics after writes (default: true).
    #[serde(default)]
    pub diagnostics: Option<bool>,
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
    execute_with_state(shell_pool, input, None, None).await
}

/// Session-aware variant wired to shared `ReadLedger` (invalidation on write) and `EditStore`
/// (persistent hashline snapshot tags and named clipboard registers `@name`).
pub async fn execute_with_state(
    shell_pool: &ShellPool,
    input: BatchEditInput,
    ledger: Option<&ReadLedger>,
    edit_store: Option<&EditStore>,
) -> Result<Value> {
    execute_with_full_state(shell_pool, input, ledger, edit_store, None).await
}

/// Full session-aware variant also wired to the persistent `LspPool` for automatic post-edit diagnostics.
pub async fn execute_with_full_state(
    shell_pool: &ShellPool,
    input: BatchEditInput,
    ledger: Option<&ReadLedger>,
    edit_store: Option<&EditStore>,
    lsp_pool: Option<&Arc<LspPool>>,
) -> Result<Value> {
    let root = resolve_root(&input.root)?;
    let mode_raw = input
        .mode
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);

    if let Some(ref mode_name) = mode_raw
        && mode_name != "hunks"
    {
        return execute_omp_edit_mode(
            shell_pool,
            &root,
            mode_name,
            input,
            ledger,
            edit_store,
            lsp_pool,
        )
        .await;
    }

    ensure!(
        !input.edits.is_empty() && input.edits.len() <= MAX_FILES_PER_BATCH,
        "edits must contain between 1 and {MAX_FILES_PER_BATCH} entries (or specify `mode` + `payload`)"
    );

    let dry_run = input.dry_run.unwrap_or(false);
    let best_effort = input.best_effort.unwrap_or(false);
    let include_diff = input.diff.unwrap_or(dry_run);
    let allow_generated = input.allow_generated.unwrap_or(false);
    let policy = build_path_policy(&root, allow_generated);

    let mut seen_paths = HashSet::new();
    let mut outcomes = Vec::with_capacity(input.edits.len());

    for spec in &input.edits {
        match stage_one(&root, spec, &policy, &mut seen_paths) {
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
    let mut changed_paths: Vec<PathBuf> = Vec::new();
    let mut changed_rel_paths: Vec<String> = Vec::new();
    let mut target_rel_paths: Vec<String> = Vec::with_capacity(outcomes.len());

    for outcome in outcomes {
        match outcome {
            StageOutcome::Failed { display, error } => {
                files_failed += 1;
                target_rel_paths.push(display.clone());
                results.push(json!({
                    "path": display,
                    "status": "error",
                    "error": error,
                }));
            }
            StageOutcome::Ready(staged) => {
                target_rel_paths.push(staged.display.clone());
                let changed = staged.created || staged.before != staged.after;
                let mut new_tag: Option<String> = None;
                if !dry_run && changed {
                    if let Some(parent) = staged.abs_path.parent()
                        && !parent.exists()
                    {
                        fs::create_dir_all(parent).with_context(|| {
                            format!("create parent directory {}", parent.display())
                        })?;
                    }
                    write_atomic(&staged.abs_path, staged.after.as_bytes())?;
                    changed_paths.push(staged.abs_path.clone());
                    changed_rel_paths.push(staged.display.clone());
                    if let Some(ledger) = ledger {
                        ledger.invalidate_path(&staged.abs_path);
                    }
                    let (_, without_bom) = strip_bom(&staged.after);
                    let norm_after = normalize_to_lf(without_bom);
                    let tag = if let Some(store) = edit_store {
                        store.record(&Location::Disk(staged.abs_path.clone()), &norm_after, None)
                    } else {
                        omp_edit::store::file_hash(&norm_after)
                    };
                    new_tag = Some(tag);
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
                if let Some(tag) = new_tag {
                    entry["new_tag"] = json!(tag);
                }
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
        "mode": "hunks",
        "dry_run": dry_run,
        "best_effort": best_effort,
        "files_changed": files_changed,
        "files_failed": files_failed,
        "results": results,
    });

    maybe_run_verify(
        shell_pool,
        &root,
        &mut payload,
        dry_run,
        files_changed,
        files_failed,
        input.verify.as_deref(),
        input.verify_timeout_sec,
    )
    .await;

    if !dry_run
        && input.diagnostics.unwrap_or(true)
        && !changed_paths.is_empty()
        && let Some(pool) = lsp_pool
        && let Some(diag) =
            lsp::collect_post_edit_diagnostics(pool, &root, &changed_paths, Duration::from_secs(4))
                .await
    {
        payload["lsp_diagnostics"] = diag;
    }

    if !dry_run && !changed_rel_paths.is_empty() {
        crate::experience::record_co_edits(&root, &changed_rel_paths);
    }

    attach_memory_hints(&root, &target_rel_paths, &mut payload);

    Ok(payload)
}

fn attach_memory_hints(root: &Path, target_rel_paths: &[String], payload: &mut Value) {
    let hints = crate::memory::memories_for_files(root, target_rel_paths, &["pitfall", "convention"], 2);
    if !hints.is_empty() {
        payload["memory_hints"] = json!(
            hints
                .into_iter()
                .map(|m| json!({
                    "id": m.id,
                    "kind": m.kind,
                    "title": m.title,
                    "snippet": m.snippet,
                    "stale": m.stale,
                }))
                .collect::<Vec<_>>()
        );
    }
}

#[allow(clippy::too_many_arguments)]
async fn maybe_run_verify(
    shell_pool: &ShellPool,
    root: &Path,
    payload: &mut Value,
    dry_run: bool,
    files_changed: usize,
    files_failed: usize,
    verify: Option<&str>,
    verify_timeout_sec: Option<u64>,
) {
    if !dry_run
        && files_changed > 0
        && files_failed == 0
        && let Some(cmd) = verify.map(str::trim).filter(|s| !s.is_empty())
    {
        let timeout_sec = verify_timeout_sec.unwrap_or(60).clamp(1, 150);
        let verify_res = shell::execute(
            shell_pool,
            ShellInput {
                action: Some("run".into()),
                root: root.to_path_buf(),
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
                if let Some(hint) = sh.get("experience_hint") {
                    v["experience_hint"] = hint.clone();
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
}

fn build_path_policy(root: &Path, allow_generated: bool) -> PathPolicy {
    let home_dir = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| root.to_path_buf());
    PathPolicy {
        cwd: root.to_path_buf(),
        home_dir,
        url_schemes: Vec::new(),
        url_alias_schemes: Vec::new(),
        plan_writable_roots: Vec::new(),
        plan_active: false,
        block_auto_generated: !allow_generated,
    }
}

struct RootGuardedWriter<'a> {
    root: PathBuf,
    dry_run: bool,
    ledger: Option<&'a ReadLedger>,
}

#[async_trait]
impl EditWriter for RootGuardedWriter<'_> {
    async fn write(&self, request: WriteRequest) -> EditResult<WriteResponse> {
        let target = resolve_creatable_path_in_root(&self.root, &request.absolute)
            .map_err(|e| EditError::apply(format!("root containment guard: {e:#}")))?;

        let dest = if let Some(ref move_to) = request.move_to {
            Some(
                resolve_creatable_path_in_root(&self.root, move_to)
                    .map_err(|e| EditError::apply(format!("root containment guard (move): {e:#}")))?,
            )
        } else {
            None
        };

        let written = request.content.clone().unwrap_or_default();
        if self.dry_run {
            return Ok(WriteResponse {
                written,
                diagnostics_json: None,
            });
        }

        match request.op {
            FileOp::Delete => {
                if target.exists() {
                    let verified = resolve_in_root(&self.root, &target)
                        .map_err(|e| EditError::apply(format!("delete guard: {e:#}")))?;
                    fs::remove_file(&verified)
                        .map_err(|e| EditError::apply(format!("delete {}: {e}", verified.display())))?;
                }
                if let Some(ledger) = self.ledger {
                    ledger.invalidate_path(&target);
                }
            }
            FileOp::Create | FileOp::Update => {
                let write_path = dest.as_ref().unwrap_or(&target);
                if let Some(parent) = write_path.parent()
                    && !parent.exists()
                {
                    fs::create_dir_all(parent)
                        .map_err(|e| EditError::apply(format!("mkdir {}: {e}", parent.display())))?;
                }
                write_atomic(write_path, written.as_bytes())
                    .map_err(|e| EditError::apply(format!("write {}: {e:#}", write_path.display())))?;
                if let Some(ref dst) = dest
                    && dst != &target
                    && target.exists()
                {
                    let _ = fs::remove_file(&target);
                }
                if let Some(ledger) = self.ledger {
                    ledger.invalidate_path(&target);
                    if let Some(ref dst) = dest {
                        ledger.invalidate_path(dst);
                    }
                }
            }
            FileOp::Noop => {}
        }

        Ok(WriteResponse {
            written,
            diagnostics_json: None,
        })
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_omp_edit_mode(
    shell_pool: &ShellPool,
    root: &Path,
    mode_name: &str,
    input: BatchEditInput,
    ledger: Option<&ReadLedger>,
    edit_store: Option<&EditStore>,
    lsp_pool: Option<&Arc<LspPool>>,
) -> Result<Value> {
    let edit_mode = EditMode::parse(mode_name).ok_or_else(|| {
        anyhow!(
            "unknown edit mode '{mode_name}'; expected one of: hunks, hashline, replace, patch, apply_patch, sloppy"
        )
    })?;
    let payload_text = input
        .payload
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .context("`payload` is required when `mode` is set to an omp-edit mode")?;

    let dry_run = input.dry_run.unwrap_or(false);
    let include_diff = input.diff.unwrap_or(dry_run);
    let allow_generated = input.allow_generated.unwrap_or(false);
    let trimmed = payload_text.trim_start();
    let raw_input = !trimmed.starts_with('{')
        && matches!(
            edit_mode,
            EditMode::Hashline | EditMode::ApplyPatch | EditMode::Sloppy
        );

    let config = SessionConfig {
        mode: edit_mode,
        policy: build_path_policy(root, allow_generated),
        allow_fuzzy: true,
        fuzzy_threshold: 0.92,
        enforce_seen_lines: false,
        max_columns: 0,
        raw_input,
    };

    // Dry runs operate on a forked EditStore so probes never mutate live tags/registers.
    let store_handle = match edit_store {
        Some(store) if dry_run => store.fork(),
        Some(store) => store.clone(),
        None => EditStore::new(),
    };
    let mut session = Session::new(config, store_handle.clone());
    session.set_args_json(payload_text);
    session.finish();

    let writer = RootGuardedWriter {
        root: root.to_path_buf(),
        dry_run,
        ledger,
    };
    let outcome = session
        .apply(ApplyRequest::default(), &writer)
        .await
        .map_err(|err| anyhow!("{err}"))?;

    let mut files_changed = 0usize;
    let mut files_failed = 0usize;
    let mut results = Vec::with_capacity(outcome.files.len());
    let mut changed_paths: Vec<PathBuf> = Vec::new();
    let mut changed_rel_paths: Vec<String> = Vec::new();
    for file in outcome.files {
        let changed = file.op != FileOp::Noop;
        if changed {
            files_changed += 1;
        }
        let has_rejection = file.rejection.is_some();
        if has_rejection {
            files_failed += 1;
        }
        let target_loc = file
            .move_to
            .as_ref()
            .map_or_else(|| file.absolute.clone(), Clone::clone);
        if !dry_run && changed && file.op != FileOp::Delete {
            changed_paths.push(target_loc.clone());
            changed_rel_paths.push(file.display.clone());
        }
        let new_tag = if file.op == FileOp::Delete {
            None
        } else {
            file.new_text.as_deref().map(omp_edit::store::file_hash).or_else(|| {
                store_handle.head_hash(&Location::Disk(target_loc))
            })
        };
        let status = if has_rejection {
            if !changed {
                "rejected"
            } else if dry_run {
                "dry_run"
            } else {
                "partial"
            }
        } else if !changed {
            "unchanged"
        } else if dry_run {
            "dry_run"
        } else {
            file.op.as_str()
        };
        let mut entry = json!({
            "path": file.display,
            "op": file.op.as_str(),
            "status": status,
            "parse_regressed": file.parse_regressed,
        });
        if let Some(rejection) = file.rejection {
            entry["rejection"] = json!(rejection);
        }
        if let Some(tag) = new_tag {
            entry["new_tag"] = json!(tag);
        }
        if !file.warnings.is_empty() {
            entry["warnings"] = json!(file.warnings);
        }
        if include_diff && !file.diff.is_empty() {
            entry["diff"] = json!(file.diff);
        }
        if !file.text.is_empty() {
            entry["summary"] = json!(file.text);
        }
        results.push(entry);
    }

    let mut response = json!({
        "mode": edit_mode.as_str(),
        "dry_run": dry_run,
        "files_changed": files_changed,
        "files_failed": files_failed,
        "results": results,
    });

    maybe_run_verify(
        shell_pool,
        root,
        &mut response,
        dry_run,
        files_changed,
        files_failed,
        input.verify.as_deref(),
        input.verify_timeout_sec,
    )
    .await;

    if !dry_run
        && input.diagnostics.unwrap_or(true)
        && !changed_paths.is_empty()
        && let Some(pool) = lsp_pool
        && let Some(diag) =
            lsp::collect_post_edit_diagnostics(pool, root, &changed_paths, Duration::from_secs(4))
                .await
    {
        response["lsp_diagnostics"] = diag;
    }

    if !dry_run && !changed_rel_paths.is_empty() {
        crate::experience::record_co_edits(root, &changed_rel_paths);
    }

    let target_rel_paths: Vec<String> = response["results"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.get("path").and_then(Value::as_str).map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    attach_memory_hints(root, &target_rel_paths, &mut response);

    Ok(response)
}

fn stage_one(
    root: &Path,
    spec: &FileEditSpec,
    policy: &PathPolicy,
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
            let text = read_utf8_file(&abs, MAX_READ_BYTES)?;
            if let Some(msg) = policy.auto_generated_message(&display, text.as_bytes()) {
                bail!("{msg}");
            }
            text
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
    if let Some(msg) = policy.auto_generated_message(&display, original.as_bytes()) {
        bail!("{msg}");
    }
    let is_notebook = abs
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("ipynb"));
    let mut working = if is_notebook {
        notebook_to_editable_text(&original, &display).map_err(|e| anyhow!("{e}"))?
    } else {
        original.replace("\r\n", "\n")
    };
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
                    let hint = closest_match_hint(&working, &target);
                    bail!("hunk #{hunk_no}: target text not found in {display}{hint}");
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
                let hint = closest_match_hint(&working, &target);
                bail!("hunk #{hunk_no}: target text not found in {display}{hint}");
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

    let after = if is_notebook {
        serialize_edited_notebook_text(Some(&original), &working, &display)
            .map_err(|e| anyhow!("{e}"))?
    } else {
        preserve_line_endings(&original, working)
    };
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

fn line_tokens(s: &str) -> HashSet<String> {
    s.split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|tok| !tok.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

fn closest_match_hint(haystack: &str, needle: &str) -> String {
    let trimmed_lines: Vec<&str> = needle
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let Some(anchor) = trimmed_lines
        .iter()
        .copied()
        .find(|l| l.len() >= 4)
        .or_else(|| trimmed_lines.iter().copied().max_by_key(|l| l.len()))
    else {
        return String::new();
    };
    let anchor_tokens = line_tokens(anchor);
    let mut best: Vec<(u32, usize, &str)> = Vec::new();

    for (idx, line) in haystack.lines().take(5000).enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let score = if trimmed == anchor {
            100
        } else if trimmed.len() >= 6 && (trimmed.contains(anchor) || anchor.contains(trimmed)) {
            85
        } else if !anchor_tokens.is_empty() {
            let cand_tokens = line_tokens(trimmed);
            if cand_tokens.is_empty() {
                0
            } else {
                let inter = anchor_tokens.intersection(&cand_tokens).count();
                let union = anchor_tokens.len() + cand_tokens.len() - inter;
                (inter * 100).checked_div(union).unwrap_or(0) as u32
            }
        } else {
            0
        };
        if score >= 50 {
            best.push((score, idx + 1, trimmed));
        }
    }

    if best.is_empty() {
        return String::new();
    }
    best.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let summary: Vec<String> = best
        .into_iter()
        .take(2)
        .map(|(_, line_no, text)| {
            let preview: String = text.chars().take(80).collect();
            let ellipsis = if text.chars().count() > 80 { "..." } else { "" };
            format!("L{line_no}: \"{preview}{ellipsis}\"")
        })
        .collect();
    format!(" (closest line(s): {})", summary.join(", "))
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
                ..Default::default()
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
                ..Default::default()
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
                ..Default::default()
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
                ..Default::default()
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
                ..Default::default()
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
                ..Default::default()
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
                ..Default::default()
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

    #[tokio::test]
    async fn auto_generated_guard_blocks_pb_go_unless_allowed() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = resolve_root(tmp.path())?;
        fs::write(
            root.join("api.pb.go"),
            "// Code generated by protoc-gen-go. DO NOT EDIT.\npackage api\nconst V = 1\n",
        )?;
        let pool = ShellPool::new();

        let blocked = execute(
            &pool,
            BatchEditInput {
                root: root.clone(),
                edits: vec![FileEditSpec {
                    path: PathBuf::from("api.pb.go"),
                    hunks: Some(vec![EditHunk {
                        target: "const V = 1".into(),
                        replacement: "const V = 2".into(),
                        start_line: None,
                        end_line: None,
                        replace_all: None,
                    }]),
                    create: None,
                    overwrite: None,
                }],
                ..Default::default()
            },
        )
        .await;
        assert!(blocked.is_err(), "auto-generated file should be blocked by default");
        assert!(format!("{:#}", blocked.unwrap_err()).contains("auto-generated"));

        let allowed = execute(
            &pool,
            BatchEditInput {
                root: root.clone(),
                allow_generated: Some(true),
                edits: vec![FileEditSpec {
                    path: PathBuf::from("api.pb.go"),
                    hunks: Some(vec![EditHunk {
                        target: "const V = 1".into(),
                        replacement: "const V = 2".into(),
                        start_line: None,
                        end_line: None,
                        replace_all: None,
                    }]),
                    create: None,
                    overwrite: None,
                }],
                ..Default::default()
            },
        )
        .await?;
        assert_eq!(allowed["files_changed"], 1);
        assert!(fs::read_to_string(root.join("api.pb.go"))?.contains("const V = 2"));
        pool.shutdown_all().await;
        Ok(())
    }

    #[tokio::test]
    async fn hashline_mode_with_snapshot_tag_and_stale_tag_rejection() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = resolve_root(tmp.path())?;
        let file = root.join("greet.py");
        let original = "def greet(name):\n    return f'hello {name}'\n";
        fs::write(&file, original)?;

        let store = EditStore::new();
        let ledger = ReadLedger::new();
        let tag = store.record(&Location::Disk(file.clone()), original, None);
        let pool = ShellPool::new();

        // Dry run preview leaves disk untouched
        let script = format!("[greet.py#{tag}]\nPUT 2.=2:\n+    return f'hi {{name}}'\n");
        let preview = execute_with_state(
            &pool,
            BatchEditInput {
                root: root.clone(),
                mode: Some("hashline".into()),
                payload: Some(script.clone()),
                dry_run: Some(true),
                ..Default::default()
            },
            Some(&ledger),
            Some(&store),
        )
        .await?;
        assert_eq!(preview["files_changed"], 1);
        assert_eq!(fs::read_to_string(&file)?, original);

        // Apply with live tag succeeds
        let applied = execute_with_state(
            &pool,
            BatchEditInput {
                root: root.clone(),
                mode: Some("hashline".into()),
                payload: Some(script.clone()),
                dry_run: Some(false),
                ..Default::default()
            },
            Some(&ledger),
            Some(&store),
        )
        .await?;
        assert_eq!(applied["files_changed"], 1);
        assert!(fs::read_to_string(&file)?.contains("hi {name}"));

        // Reusing stale tag now fails cleanly
        let stale = execute_with_state(
            &pool,
            BatchEditInput {
                root: root.clone(),
                mode: Some("hashline".into()),
                payload: Some(script),
                ..Default::default()
            },
            Some(&ledger),
            Some(&store),
        )
        .await;
        assert!(stale.is_err(), "stale hashline tag should be rejected");
        pool.shutdown_all().await;
        Ok(())
    }

    #[tokio::test]
    async fn apply_patch_mode_dry_run_and_apply() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = resolve_root(tmp.path())?;
        fs::write(root.join("note.txt"), "alpha\nbeta\ngamma\n")?;
        let pool = ShellPool::new();

        let patch = "*** Begin Patch\n*** Update File: note.txt\n@@\n alpha\n-beta\n+BETA\n gamma\n*** End Patch\n";
        let preview = execute(
            &pool,
            BatchEditInput {
                root: root.clone(),
                mode: Some("apply_patch".into()),
                payload: Some(patch.into()),
                dry_run: Some(true),
                ..Default::default()
            },
        )
        .await?;
        assert_eq!(preview["files_changed"], 1);
        assert_eq!(fs::read_to_string(root.join("note.txt"))?, "alpha\nbeta\ngamma\n");

        let applied = execute(
            &pool,
            BatchEditInput {
                root: root.clone(),
                mode: Some("apply_patch".into()),
                payload: Some(patch.into()),
                dry_run: Some(false),
                ..Default::default()
            },
        )
        .await?;
        assert_eq!(applied["files_changed"], 1);
        assert_eq!(fs::read_to_string(root.join("note.txt"))?, "alpha\nBETA\ngamma\n");
        pool.shutdown_all().await;
        Ok(())
    }

    #[tokio::test]
    async fn notebook_ipynb_edit_preserves_json_structure() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = resolve_root(tmp.path())?;
        fs::write(
            root.join("analysis.ipynb"),
            r#"{"cells":[{"cell_type":"code","source":["val = 1\n","print(val)"],"metadata":{},"outputs":[]}],"metadata":{},"nbformat":4,"nbformat_minor":5}"#,
        )?;
        let pool = ShellPool::new();
        let res = execute(
            &pool,
            BatchEditInput {
                root: root.clone(),
                edits: vec![FileEditSpec {
                    path: PathBuf::from("analysis.ipynb"),
                    hunks: Some(vec![EditHunk {
                        target: "val = 1".into(),
                        replacement: "val = 42".into(),
                        start_line: None,
                        end_line: None,
                        replace_all: None,
                    }]),
                    create: None,
                    overwrite: None,
                }],
                ..Default::default()
            },
        )
        .await?;
        assert_eq!(res["files_changed"], 1);
        let parsed: Value = serde_json::from_str(&fs::read_to_string(root.join("analysis.ipynb"))?)?;
        let src = parsed["cells"][0]["source"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect::<String>();
        assert!(src.contains("val = 42"), "{src}");
        pool.shutdown_all().await;
        Ok(())
    }

    #[test]
    fn batch_edit_accepts_common_field_aliases() -> Result<()> {
        let spec: FileEditSpec = serde_json::from_value(json!({
            "file": "src/demo.rs",
            "hunks": [
                { "old_text": "foo", "new_text": "bar" },
                { "old_code": "baz", "new_code": "qux" }
            ]
        }))?;
        assert_eq!(spec.path, PathBuf::from("src/demo.rs"));
        let hunks = spec.hunks.unwrap();
        assert_eq!(hunks[0].target, "foo");
        assert_eq!(hunks[0].replacement, "bar");
        assert_eq!(hunks[1].target, "baz");
        assert_eq!(hunks[1].replacement, "qux");
        Ok(())
    }

    #[tokio::test]
    async fn batch_edit_not_found_reports_closest_line_hint() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = resolve_root(tmp.path())?;
        fs::write(
            root.join("demo.rs"),
            "fn alpha() {}\nfn compute_widget_score(x: i32) -> i32 {\n    x + 1\n}\n",
        )?;
        let pool = ShellPool::new();
        let err = execute(
            &pool,
            BatchEditInput {
                root,
                edits: vec![FileEditSpec {
                    path: PathBuf::from("demo.rs"),
                    hunks: Some(vec![EditHunk {
                        target: "fn compute_widget_score(x: i64) -> i64 {".into(),
                        replacement: "fn compute_widget_score(x: i64) -> i64 { // updated".into(),
                        start_line: None,
                        end_line: None,
                        replace_all: None,
                    }]),
                    create: None,
                    overwrite: None,
                }],
                ..Default::default()
            },
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("closest line(s): L2:"), "{err}");
        pool.shutdown_all().await;
        Ok(())
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn batch_edit_attaches_file_bound_memory_hints_on_dry_run_and_write() -> Result<()> {
        let _guard = crate::memory::MEMORY_ENV_LOCK.lock().unwrap();
        let tmp = tempfile::tempdir()?;
        let repo_dir = tmp.path().join("repo");
        fs::create_dir_all(&repo_dir)?;
        let root = resolve_root(&repo_dir)?;
        let mem_db = tmp.path().join("be_mem.sqlite");
        fs::create_dir_all(root.join("src"))?;
        fs::write(root.join("src/guarded.rs"), "pub fn val() -> i32 { 1 }\n")?;
        fs::write(root.join("src/plain.rs"), "pub fn other() -> i32 { 1 }\n")?;
        unsafe {
            std::env::set_var("OMP_MEMORY_DB", &mem_db);
        }

        crate::memory::execute(crate::memory::MemoryInput {
            action: "retain".into(),
            root: Some(root.clone()),
            title: Some("Guarded File Pitfall".into()),
            content: Some("Always keep val() non-zero.".into()),
            kind: Some("pitfall".into()),
            files: Some(vec!["src/guarded.rs".into()]),
            importance: Some(0.9),
            ..Default::default()
        })?;

        let pool = ShellPool::new();
        // Dry-run on guarded file surfaces memory_hints before writing.
        let dry = execute(
            &pool,
            BatchEditInput {
                root: root.clone(),
                dry_run: Some(true),
                edits: vec![FileEditSpec {
                    path: PathBuf::from("src/guarded.rs"),
                    hunks: Some(vec![EditHunk {
                        target: "1".into(),
                        replacement: "2".into(),
                        start_line: None,
                        end_line: None,
                        replace_all: None,
                    }]),
                    create: None,
                    overwrite: None,
                }],
                ..Default::default()
            },
        )
        .await?;
        assert_eq!(dry["memory_hints"][0]["title"], "Guarded File Pitfall");

        // Actual write also includes memory_hints.
        let written = execute(
            &pool,
            BatchEditInput {
                root: root.clone(),
                edits: vec![FileEditSpec {
                    path: PathBuf::from("src/guarded.rs"),
                    hunks: Some(vec![EditHunk {
                        target: "1".into(),
                        replacement: "2".into(),
                        start_line: None,
                        end_line: None,
                        replace_all: None,
                    }]),
                    create: None,
                    overwrite: None,
                }],
                ..Default::default()
            },
        )
        .await?;
        assert_eq!(written["memory_hints"][0]["title"], "Guarded File Pitfall");

        // File with no bound memory omits `memory_hints` completely.
        let plain = execute(
            &pool,
            BatchEditInput {
                root,
                dry_run: Some(true),
                edits: vec![FileEditSpec {
                    path: PathBuf::from("src/plain.rs"),
                    hunks: Some(vec![EditHunk {
                        target: "1".into(),
                        replacement: "2".into(),
                        start_line: None,
                        end_line: None,
                        replace_all: None,
                    }]),
                    create: None,
                    overwrite: None,
                }],
                ..Default::default()
            },
        )
        .await?;
        assert!(plain.get("memory_hints").is_none());

        pool.shutdown_all().await;
        unsafe {
            std::env::remove_var("OMP_MEMORY_DB");
        }
        Ok(())
    }
}
