//! Native Rust `SessionStart` hook for Google Antigravity.
//!
//! Reads the hook JSON payload from stdin, resolves the active workspace root,
//! collects a compact Git + project + 2-level layout snapshot (plus >24 KB rule
//! truncation warnings) capped at <=1500 UTF-8 bytes, and emits Antigravity's
//! `injectSteps` JSON protocol. Always exits 0 with `{}` on any error so session
//! startup is never blocked.

use std::{
    env, fs,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde_json::{Value, json};
use tokio::{process::Command, time::timeout};

use crate::{memory, output_budget::slice_utf8, read_ledger::short_blake3, repo_index};

const MAX_STDIN_BYTES: usize = 256 * 1024;
const STDIN_TIMEOUT_MS: u64 = 500;
const GIT_TIMEOUT_MS: u64 = 600;
const SESSION_START_DEADLINE_MS: u64 = 3_500;
const PRE_INVOCATION_DEADLINE_MS: u64 = 1_800;
const POST_TURN_DEADLINE_MS: u64 = 250;
const POST_TURN_STDIN_TIMEOUT_MS: u64 = 180;
const POST_TURN_TAIL_MAX_BYTES: usize = 64 * 1024;
const MAX_SNAPSHOT_BYTES: usize = 2_400;
const MAX_VERIFIED_LINE_BYTES: usize = 140;
const MAX_PRE_INVOCATION_BYTES: usize = 700;
const MAX_PRE_INVOCATION_SEEN_ENTRIES: usize = 512;
const NESTED_AGENTS_TIMEOUT_MS: u64 = 200;
const ANTIGRAVITY_RULE_MAX_BYTES: u64 = 24_000;

const IGNORED_DIRS: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    "node_modules",
    "dist",
    "build",
    "out",
    "target",
    ".next",
    ".nuxt",
    ".svelte-kit",
    ".cache",
    ".turbo",
    "coverage",
    "__pycache__",
    ".venv",
    "venv",
    ".tox",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".gradle",
    ".idea",
    ".vscode",
    ".cocoindex_code",
    ".migration-runtime",
    ".air",
    ".direnv",
    ".terraform",
    ".parcel-cache",
    ".eslintcache",
    ".vite",
    ".pnpm-store",
    ".yarn",
    "vendor",
];

const IGNORED_LAYOUT_FILES: &[&str] = &[".DS_Store", "Thumbs.db", "desktop.ini"];

const PROJECT_MARKERS: &[&str] = &[
    "Cargo.toml",
    "package.json",
    "pnpm-workspace.yaml",
    "go.mod",
    "pyproject.toml",
    "requirements.txt",
    "pom.xml",
    "build.gradle",
    "build.gradle.kts",
    "CMakeLists.txt",
    "Makefile",
    "tsconfig.json",
    "deno.json",
    "composer.json",
    "Gemfile",
    "pubspec.yaml",
    "Package.swift",
];

const WORKSPACE_RULE_FILES: &[&str] = &["AGENTS.md", "GEMINI.md", "CLAUDE.md"];
const WORKSPACE_RULE_DIRS: &[&str] = &[".agent/rules", ".agents/rules", ".gemini/rules"];

const HARDENED_GIT_ARGS: &[&str] = &[
    "--no-optional-locks",
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.quotePath=false",
    "-c",
    "diff.external=",
    "-c",
    "gpg.program=false",
    "-c",
    "gpg.openpgp.program=false",
    "-c",
    "gpg.ssh.program=false",
    "-c",
    "gpg.x509.program=false",
    "--no-pager",
];

/// Entry point invoked by `omp-toolkit session-start`.
/// Always returns a valid Antigravity hook JSON object (`{}` on empty/error/timeout).
pub async fn run_hook(cli_root: Option<PathBuf>) -> Value {
    let raw = read_stdin_bounded(Duration::from_millis(STDIN_TIMEOUT_MS));
    timeout(
        Duration::from_millis(SESSION_START_DEADLINE_MS),
        build_hook_response_from_json(&raw, cli_root.as_deref()),
    )
    .await
    .unwrap_or_else(|_| json!({}))
}

/// Entry point invoked by `omp-toolkit pre-invocation`.
/// Auto-recalls prompt-relevant project/global memories at most once per unique
/// `(conversationId, lastUserInput)` so tool loops within a turn never repeat or bust cache.
pub async fn run_pre_invocation_hook(cli_root: Option<PathBuf>) -> Value {
    let raw = read_stdin_bounded(Duration::from_millis(STDIN_TIMEOUT_MS));
    timeout(
        Duration::from_millis(PRE_INVOCATION_DEADLINE_MS),
        tokio::task::spawn_blocking(move || {
            build_pre_invocation_response_from_json(&raw, cli_root.as_deref())
        }),
    )
    .await
    .ok()
    .and_then(Result::ok)
    .unwrap_or_else(|| json!({}))
}

/// Entry point invoked by `omp-toolkit post-turn` (Antigravity `Stop` hook).
/// Consolidates turn-end co-edit signals and maintains memory ROI in <=250ms,
/// unconditionally returning `{}` so it never triggers an extra LLM turn (0 token cost).
pub async fn run_post_turn_hook(cli_root: Option<PathBuf>) -> Value {
    let raw = read_stdin_bounded(Duration::from_millis(POST_TURN_STDIN_TIMEOUT_MS));
    let _ = timeout(
        Duration::from_millis(POST_TURN_DEADLINE_MS),
        tokio::task::spawn_blocking(move || {
            build_post_turn_from_json(&raw, cli_root.as_deref())
        }),
    )
    .await;
    json!({})
}

/// Pure testable entry point for Antigravity `Stop` (`post-turn`) hook.
/// Always returns `{}` regardless of input or errors.
pub fn build_post_turn_from_json(raw_stdin: &str, cli_root: Option<&Path>) -> Value {
    if crate::experience::is_disabled() || raw_stdin.trim().is_empty() {
        return json!({});
    }
    let payload: Value = match serde_json::from_str::<Value>(raw_stdin.trim()) {
        Ok(v) if v.is_object() => v,
        _ => return json!({}),
    };

    if let Some(reason) = payload
        .get("terminationReason")
        .or_else(|| payload.get("termination_reason"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && reason != "NO_TOOL_CALL"
    {
        return json!({});
    }
    if payload
        .get("continuationActive")
        .or_else(|| payload.get("continuation_active"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return json!({});
    }

    let Some(workspace) = resolve_workspace(&payload, cli_root) else {
        return json!({});
    };
    if is_home_or_fs_root(&workspace) {
        return json!({});
    }

    let conv_id = payload
        .get("conversationId")
        .or_else(|| payload.get("conversation_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("default");

    if let Some(transcript_raw) = payload
        .get("transcriptPath")
        .or_else(|| payload.get("transcript_path"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let transcript_path = expand_tilde(transcript_raw);
        if transcript_path.is_file() {
            let edited = harvest_transcript_co_edits(&transcript_path, conv_id, &workspace);
            if !edited.is_empty() {
                crate::experience::record_co_edits(&workspace, &edited);
            }
        }
    }

    let _ = crate::experience::maintain_roi(&workspace);
    json!({})
}

/// Pure testable entry point for `PreInvocation` from raw stdin JSON + optional `--root` fallback.
pub fn build_pre_invocation_response_from_json(raw_stdin: &str, cli_root: Option<&Path>) -> Value {
    let payload: Value = if raw_stdin.trim().is_empty() {
        return json!({});
    } else {
        match serde_json::from_str::<Value>(raw_stdin.trim()) {
            Ok(v) if v.is_object() => v,
            _ => return json!({}),
        }
    };

    let Some(workspace) = resolve_workspace(&payload, cli_root) else {
        return json!({});
    };
    if is_home_or_fs_root(&workspace) {
        return json!({});
    }

    let prompt = payload
        .get("lastUserInput")
        .or_else(|| payload.get("last_user_input"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if prompt.chars().count() < 2 {
        return json!({});
    }

    let conv_id = payload
        .get("conversationId")
        .or_else(|| payload.get("conversation_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("default");

    let prompt_hash = short_blake3(format!("{conv_id}\0{prompt}").as_bytes());
    if already_seen_prompt(conv_id, &prompt_hash) {
        return json!({});
    }

    let briefs = memory::recall_for_prompt(&workspace, prompt, 3);
    if briefs.is_empty() {
        return json!({});
    }
    let injected_ids: Vec<i64> = briefs.iter().map(|b| b.id).collect();
    memory::record_memory_injections(&injected_ids);

    let mut lines = vec!["[omp-toolkit auto-memory] Relevant project memories for this prompt:".to_owned()];
    for b in briefs {
        let stale_tag = if b.stale { " [stale]" } else { "" };
        if b.snippet.is_empty() {
            lines.push(format!("  - [{}] {}{}", b.kind, b.title, stale_tag));
        } else {
            lines.push(format!(
                "  - [{}] {}{}: {}",
                b.kind, b.title, stale_tag, b.snippet
            ));
        }
    }
    let msg = fit_to_bytes(
        &lines.join("\n"),
        MAX_PRE_INVOCATION_BYTES,
        "... [auto-memory capped]",
    );
    json!({
        "injectSteps": [
            {
                "systemMessage": {
                    "systemMessage": msg
                }
            }
        ]
    })
}

fn hook_state_subdir(subdir: &str) -> Option<PathBuf> {
    if let Ok(custom) = env::var("OMP_HOOK_STATE_DIR") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed).join(subdir));
        }
    }
    #[cfg(target_os = "windows")]
    let base = env::var_os("LOCALAPPDATA")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    #[cfg(not(target_os = "windows"))]
    let base = env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")));
    base.map(|dir| dir.join("omp-toolkit").join(subdir))
}

fn pre_invocation_seen_dir() -> Option<PathBuf> {
    hook_state_subdir("pre_invocation_seen")
}

fn post_turn_cursors_dir() -> Option<PathBuf> {
    hook_state_subdir("post_turn_cursors")
}

fn decode_arg_string(val: &Value) -> Option<String> {
    let raw = val.as_str()?.trim();
    if raw.is_empty() {
        return None;
    }
    if raw.len() >= 2
        && raw.starts_with('"')
        && raw.ends_with('"')
        && let Ok(unquoted) = serde_json::from_str::<String>(raw)
    {
        return Some(unquoted);
    }
    Some(raw.to_owned())
}

fn workspace_rel_path(canonical_ws: &Path, raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let p = Path::new(trimmed);
    if p.is_absolute() {
        let canon = crate::path_guard::canonicalize_clean(p).unwrap_or_else(|_| p.to_path_buf());
        let rel = canon.strip_prefix(canonical_ws).ok()?;
        let s = rel.to_string_lossy().replace('\\', "/");
        if s.is_empty() { None } else { Some(s) }
    } else {
        let norm = trimmed.replace('\\', "/").trim_start_matches("./").to_owned();
        if norm.is_empty() || norm.starts_with("..") {
            None
        } else {
            Some(norm)
        }
    }
}

fn harvest_transcript_co_edits(
    transcript_path: &Path,
    conv_id: &str,
    workspace: &Path,
) -> Vec<String> {
    let Ok(meta) = fs::metadata(transcript_path) else {
        return Vec::new();
    };
    let file_len = meta.len();
    if file_len == 0 {
        return Vec::new();
    }

    let key = short_blake3(format!("{conv_id}\0{}", transcript_path.display()).as_bytes());
    let cursor_dir = post_turn_cursors_dir();
    let cursor_file = cursor_dir.as_ref().map(|d| d.join(format!("{key}.txt")));
    let prev_offset: u64 = cursor_file
        .as_ref()
        .and_then(|p| fs::read_to_string(p).ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);

    if prev_offset == file_len {
        return Vec::new();
    }
    let start_offset = if prev_offset > file_len
        || file_len.saturating_sub(prev_offset) > POST_TURN_TAIL_MAX_BYTES as u64
    {
        file_len.saturating_sub(POST_TURN_TAIL_MAX_BYTES as u64)
    } else {
        prev_offset
    };

    let Ok(mut f) = fs::File::open(transcript_path) else {
        return Vec::new();
    };
    if start_offset > 0 && f.seek(SeekFrom::Start(start_offset)).is_err() {
        return Vec::new();
    }
    let to_read = (file_len - start_offset).min(POST_TURN_TAIL_MAX_BYTES as u64) as usize;
    let mut buf = vec![0u8; to_read];
    let Ok(n) = f.read(&mut buf) else {
        return Vec::new();
    };
    buf.truncate(n);

    // Advance cursor atomically before parsing.
    if let (Some(dir), Some(marker)) = (&cursor_dir, &cursor_file) {
        let _ = fs::create_dir_all(dir);
        let tmp = dir.join(format!(".{key}.{}.tmp", std::process::id()));
        if fs::write(&tmp, file_len.to_string()).is_ok() && fs::rename(&tmp, marker).is_err() {
            let _ = fs::remove_file(&tmp);
        }
        if std::process::id().is_multiple_of(32) {
            prune_pre_invocation_seen_dir(dir);
        }
    }

    let text = String::from_utf8_lossy(&buf);
    let slice = if start_offset > 0 {
        match text.find('\n') {
            Some(pos) => &text[pos + 1..],
            None => return Vec::new(),
        }
    } else {
        &text
    };

    let canonical_ws =
        crate::path_guard::canonicalize_clean(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let mut edited = Vec::new();
    for line in slice.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.starts_with('{') {
            continue;
        }
        let Ok(rec) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let Some(tcs) = rec.get("tool_calls").and_then(Value::as_array) else {
            continue;
        };
        for tc in tcs {
            let name = tc.get("name").and_then(Value::as_str).unwrap_or("");
            let Some(args) = tc.get("args").and_then(Value::as_object) else {
                continue;
            };
            match name {
                "edit_file" | "write_file" => {
                    if let Some(p_val) = args.get("Path").or_else(|| args.get("path"))
                        && let Some(raw_p) = decode_arg_string(p_val)
                        && let Some(rel) = workspace_rel_path(&canonical_ws, &raw_p)
                        && !edited.contains(&rel)
                    {
                        edited.push(rel);
                    }
                }
                "mcp_omp-toolkit_omp_batch_edit" => {
                    if let Some(root_val) = args.get("root")
                        && let Some(raw_root) = decode_arg_string(root_val)
                    {
                        let cand_root = crate::path_guard::canonicalize_clean(Path::new(&raw_root))
                            .unwrap_or_else(|_| PathBuf::from(raw_root));
                        if cand_root != canonical_ws {
                            continue;
                        }
                    }
                    if let Some(edits_val) = args.get("edits") {
                        let parsed_edits: Option<Value> = if edits_val.is_array() {
                            Some(edits_val.clone())
                        } else if let Some(s) = edits_val.as_str() {
                            serde_json::from_str::<Value>(s).ok()
                        } else {
                            None
                        };
                        if let Some(arr) = parsed_edits.as_ref().and_then(Value::as_array) {
                            for item in arr {
                                if let Some(raw_p) = item.get("path").and_then(Value::as_str)
                                    && let Some(rel) = workspace_rel_path(&canonical_ws, raw_p)
                                    && !edited.contains(&rel)
                                {
                                    edited.push(rel);
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    edited
}

/// Lock-free sharded per-conversation dedup: returns `true` if `(conv_id, prompt_hash)`
/// was already processed, otherwise atomically records it without racing other conversations.
fn already_seen_prompt(conv_id: &str, prompt_hash: &str) -> bool {
    let Some(dir) = pre_invocation_seen_dir() else {
        return false;
    };
    let key = short_blake3(conv_id.as_bytes());
    let marker = dir.join(format!("{key}.txt"));
    if fs::read_to_string(&marker)
        .ok()
        .is_some_and(|existing| existing.trim() == prompt_hash)
    {
        return true;
    }

    let _ = fs::create_dir_all(&dir);
    let tmp = dir.join(format!(".{key}.{}.tmp", std::process::id()));
    if fs::write(&tmp, prompt_hash).is_ok() && fs::rename(&tmp, &marker).is_err() {
        let _ = fs::remove_file(&tmp);
    }

    if std::process::id().is_multiple_of(32) {
        prune_pre_invocation_seen_dir(&dir);
    }
    false
}

fn prune_pre_invocation_seen_dir(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(SystemTime, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            if path.extension().and_then(|s| s.to_str()) != Some("txt") {
                return None;
            }
            let modified = e.metadata().ok()?.modified().ok().unwrap_or(UNIX_EPOCH);
            Some((modified, path))
        })
        .collect();
    if files.len() <= MAX_PRE_INVOCATION_SEEN_ENTRIES {
        return;
    }
    files.sort_by_key(|(modified, _)| *modified);
    let remove_n = files.len() - MAX_PRE_INVOCATION_SEEN_ENTRIES;
    for (_, path) in files.into_iter().take(remove_n) {
        let _ = fs::remove_file(path);
    }
}

/// Pure testable entry point from raw stdin JSON + optional CLI `--root` fallback.
pub async fn build_hook_response_from_json(raw_stdin: &str, cli_root: Option<&Path>) -> Value {
    let payload: Value = if raw_stdin.trim().is_empty() {
        Value::Object(Default::default())
    } else {
        match serde_json::from_str::<Value>(raw_stdin.trim()) {
            Ok(v) if v.is_object() => v,
            _ => return json!({}),
        }
    };

    let Some(workspace) = resolve_workspace(&payload, cli_root) else {
        return json!({});
    };
    let Some(snapshot) = build_workspace_snapshot(&workspace).await else {
        return json!({});
    };

    json!({
        "injectSteps": [
            {
                "systemMessage": {
                    "systemMessage": snapshot
                }
            }
        ]
    })
}

fn read_stdin_bounded(limit: Duration) -> String {
    let (tx, rx) = mpsc::channel::<String>();
    thread::spawn(move || {
        let mut stdin = std::io::stdin();
        let mut buf = Vec::with_capacity(4096);
        let mut chunk = [0u8; 4096];
        loop {
            match stdin.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    let remain = MAX_STDIN_BYTES.saturating_sub(buf.len());
                    if remain == 0 {
                        break;
                    }
                    let take = n.min(remain);
                    buf.extend_from_slice(&chunk[..take]);
                    if is_complete_json_object(&buf) {
                        break;
                    }
                    if buf.len() >= MAX_STDIN_BYTES {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        let _ = tx.send(String::from_utf8_lossy(&buf).into_owned());
    });
    rx.recv_timeout(limit).unwrap_or_default()
}

fn is_complete_json_object(bytes: &[u8]) -> bool {
    let trimmed = bytes
        .iter()
        .copied()
        .skip_while(|b| b.is_ascii_whitespace())
        .collect::<Vec<u8>>();
    let end = trimmed
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .map(|i| i + 1)
        .unwrap_or(0);
    if end < 2 || trimmed[0] != b'{' || trimmed[end - 1] != b'}' {
        return false;
    }
    serde_json::from_slice::<Value>(&trimmed[..end])
        .map(|v| v.is_object())
        .unwrap_or(false)
}

fn resolve_home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    let raw = env::var_os("USERPROFILE").or_else(|| env::var_os("HOME"));
    #[cfg(not(windows))]
    let raw = env::var_os("HOME").or_else(|| env::var_os("USERPROFILE"));
    raw.map(PathBuf::from).filter(|p| p.is_absolute())
}

fn expand_tilde(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~" {
        if let Some(home) = resolve_home_dir() {
            return home;
        }
    } else if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
        && let Some(home) = resolve_home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(trimmed)
}

fn is_home_or_fs_root(path: &Path) -> bool {
    let canon = crate::path_guard::canonicalize_clean(path).unwrap_or_else(|_| path.to_path_buf());
    if canon.parent().is_none() {
        return true;
    }
    if let Some(home) = resolve_home_dir() {
        let canon_home = crate::path_guard::canonicalize_clean(&home).unwrap_or(home);
        if canon == canon_home {
            return true;
        }
    }
    false
}

fn is_plugin_install_dir(path: &Path) -> bool {
    let norm = path.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
    norm.contains("/.gemini/config/plugins/")
        || norm.contains("/.gemini/antigravity/plugins/")
        || norm.contains("/.agents/plugins/")
}

fn collect_explicit_workspaces(payload: &Value) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for key in [
        "workspacePaths",
        "workspace_paths",
        "workspaceRoots",
        "workspace_roots",
    ] {
        if let Some(arr) = payload.get(key).and_then(Value::as_array) {
            for item in arr {
                if let Some(s) = item.as_str()
                    && !s.trim().is_empty()
                {
                    let p = expand_tilde(s);
                    if p.is_absolute() && p.is_dir() {
                        out.push(p);
                    }
                }
            }
        }
    }
    out
}

fn resolve_workspace(payload: &Value, cli_root: Option<&Path>) -> Option<PathBuf> {
    let explicit = collect_explicit_workspaces(payload);
    let non_home_explicit: Vec<PathBuf> = explicit
        .iter()
        .filter(|p| !is_home_or_fs_root(p))
        .cloned()
        .collect();
    let primary = non_home_explicit
        .first()
        .or_else(|| explicit.first())
        .cloned();
    let primary_is_home = primary.as_deref().is_some_and(is_home_or_fs_root);

    let valid_cwd = payload
        .get("cwd")
        .and_then(Value::as_str)
        .map(expand_tilde)
        .filter(|p| p.is_absolute() && p.is_dir() && !is_plugin_install_dir(p));

    let chosen = match (primary, valid_cwd) {
        (Some(p), Some(cwd)) => {
            if is_home_or_fs_root(&cwd) {
                Some(p)
            } else if primary_is_home {
                Some(cwd)
            } else {
                let canon_cwd =
                    crate::path_guard::canonicalize_clean(&cwd).unwrap_or_else(|_| cwd.clone());
                let inside_explicit = non_home_explicit.iter().any(|r| {
                    let cr =
                        crate::path_guard::canonicalize_clean(r).unwrap_or_else(|_| r.clone());
                    canon_cwd.starts_with(&cr)
                });
                if inside_explicit { Some(cwd) } else { Some(p) }
            }
        }
        (Some(p), None) => Some(p),
        (None, Some(cwd)) => Some(cwd),
        (None, None) => cli_root.filter(|p| p.is_dir()).map(Path::to_path_buf),
    }?;

    Some(chosen)
}

/// Build a compact startup snapshot (<= 2400 UTF-8 bytes) for `workspace_dir`.
pub async fn build_workspace_snapshot(workspace_dir: &Path) -> Option<String> {
    if !workspace_dir.is_dir() {
        return None;
    }
    let is_home_root = is_home_or_fs_root(workspace_dir);
    let header = format!(
        "[omp-toolkit startup snapshot] Workspace: {}",
        workspace_dir.display()
    );

    let git_summary = collect_git_summary(workspace_dir).await;
    let project_summary = if is_home_root {
        None
    } else {
        collect_project_markers(workspace_dir)
    };
    let verified_cmds = if is_home_root {
        None
    } else {
        collect_verified_commands_line(workspace_dir)
    };
    let layout_summary = if is_home_root {
        None
    } else {
        collect_two_level_layout(workspace_dir)
    };
    let nested_agents = if is_home_root {
        None
    } else {
        collect_nested_agents_md(workspace_dir)
    };
    let index_hint = if is_home_root {
        None
    } else {
        repo_index::read_cached_map_hint(workspace_dir, 350)
    };
    let memory_summary = if is_home_root {
        None
    } else {
        collect_project_memory_summary(workspace_dir)
    };
    let rule_notice = if is_home_root {
        None
    } else {
        detect_oversized_rule_notice(workspace_dir)
    };

    let mut body_sections: Vec<String> = Vec::new();
    if let Some(g) = git_summary {
        body_sections.push(g);
    }
    if let Some(p) = project_summary {
        body_sections.push(p);
    }
    if let Some(v) = verified_cmds {
        body_sections.push(v);
    }
    if let Some(idx) = index_hint {
        body_sections.push(idx);
    }
    if let Some(mem) = memory_summary {
        body_sections.push(mem);
    }
    if let Some(ag) = nested_agents {
        body_sections.push(ag);
    }
    if let Some(l) = layout_summary {
        body_sections.push(l);
    }

    if body_sections.is_empty() && rule_notice.is_none() {
        return None;
    }

    let mut parts = vec![header];
    parts.extend(body_sections);
    let base = parts.join("\n");

    let combined = match &rule_notice {
        Some(notice) => format!("{base}\n{notice}"),
        None => base.clone(),
    };
    if combined.len() <= MAX_SNAPSHOT_BYTES {
        return Some(combined);
    }

    if let Some(notice) = rule_notice {
        let reserved = notice.len() + 1;
        if MAX_SNAPSHOT_BYTES > reserved + 64 {
            let capped_base = fit_to_bytes(&base, MAX_SNAPSHOT_BYTES - reserved, "... [snapshot capped]");
            let res = format!("{capped_base}\n{notice}");
            if res.len() <= MAX_SNAPSHOT_BYTES {
                return Some(res);
            }
        }
    }

    Some(fit_to_bytes(&combined, MAX_SNAPSHOT_BYTES, "... [snapshot capped]"))
}

fn collect_verified_commands_line(workspace_dir: &Path) -> Option<String> {
    let cmds = crate::experience::top_verified_commands(workspace_dir, 3);
    if cmds.is_empty() {
        return None;
    }
    let mut line = String::from("Verified: ");
    let mut added = 0usize;
    for (family, cmd) in cmds {
        let piece = format!("{family}=`{cmd}`");
        let sep = if added == 0 { "" } else { " | " };
        if line.len() + sep.len() + piece.len() <= MAX_VERIFIED_LINE_BYTES {
            line.push_str(sep);
            line.push_str(&piece);
            added += 1;
        } else if added == 0 {
            let budget = MAX_VERIFIED_LINE_BYTES.saturating_sub(line.len() + 3);
            if budget >= 12 {
                line.push_str(slice_utf8(&piece, budget));
                line.push_str("...");
                added += 1;
            }
            break;
        }
    }
    if added == 0 { None } else { Some(line) }
}

fn fit_to_bytes(text: &str, limit: usize, marker: &str) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    if limit <= marker.len() + 2 {
        return slice_utf8(text, limit).to_owned();
    }
    let body_budget = limit - marker.len() - 1;
    let mut trimmed = slice_utf8(text, body_budget);
    if let Some(nl) = trimmed.rfind('\n')
        && nl >= (body_budget * 5) / 10
    {
        trimmed = &trimmed[..nl];
    }
    let out = format!("{trimmed}\n{marker}");
    if out.len() <= limit {
        out
    } else {
        slice_utf8(&out, limit).to_owned()
    }
}

async fn run_git(workspace_dir: &Path, args: &[&str]) -> Option<String> {
    let mut cmd = Command::new("git");
    cmd.args(HARDENED_GIT_ARGS)
        .arg("-C")
        .arg(workspace_dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never");
    let out = timeout(Duration::from_millis(GIT_TIMEOUT_MS), cmd.output())
        .await
        .ok()?
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

async fn collect_git_summary(workspace_dir: &Path) -> Option<String> {
    let branch_raw = run_git(workspace_dir, &["rev-parse", "--abbrev-ref", "HEAD"]).await?;
    let branch_trimmed = branch_raw.trim();
    let branch_label = if branch_trimmed == "HEAD" || branch_trimmed.is_empty() {
        let sha = run_git(workspace_dir, &["rev-parse", "--short", "HEAD"])
            .await
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "detached".to_owned());
        format!("detached `{sha}`")
    } else {
        format!("branch `{branch_trimmed}`")
    };

    let mut lines = vec![format!("Git: {branch_label}")];

    if let Some(status_raw) = run_git(workspace_dir, &["status", "--porcelain=v1"]).await {
        let entries: Vec<String> = status_raw
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(|l| l.to_owned())
            .collect();
        if entries.is_empty() {
            lines.push("Status: clean".to_owned());
        } else {
            let shown: Vec<&str> = entries.iter().take(8).map(String::as_str).collect();
            let extra = entries.len().saturating_sub(shown.len());
            if extra > 0 {
                lines.push(format!(
                    "Modified ({}): {} (+{extra} more)",
                    entries.len(),
                    shown.join(", ")
                ));
            } else {
                lines.push(format!("Modified ({}): {}", entries.len(), shown.join(", ")));
            }
        }
    }

    if let Some(log_raw) = run_git(workspace_dir, &["log", "-n", "3", "--oneline"]).await {
        let commits: Vec<&str> = log_raw
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .take(3)
            .collect();
        if !commits.is_empty() {
            lines.push("Recent commits:".to_owned());
            for c in commits {
                let capped = slice_utf8(c, 72);
                lines.push(format!("  - {capped}"));
            }
        }
    }

    Some(lines.join("\n"))
}

fn collect_project_markers(workspace_dir: &Path) -> Option<String> {
    let mut found = Vec::new();
    for marker in PROJECT_MARKERS {
        if workspace_dir.join(marker).is_file() {
            found.push(*marker);
        }
    }
    if found.is_empty() {
        return None;
    }
    let mut lines = vec!["Project:".to_owned()];
    for m in found.into_iter().take(6) {
        lines.push(format!("  - {m}"));
    }
    Some(lines.join("\n"))
}

fn collect_two_level_layout(workspace_dir: &Path) -> Option<String> {
    let read_dir = fs::read_dir(workspace_dir).ok()?;
    let mut dirs = Vec::new();
    let mut files = Vec::new();

    for entry in read_dir.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            if IGNORED_DIRS.contains(&name.as_str()) {
                continue;
            }
            dirs.push((name, entry.path()));
        } else if ft.is_file() {
            if IGNORED_LAYOUT_FILES.contains(&name.as_str()) {
                continue;
            }
            files.push(name);
        }
    }
    dirs.sort_by(|a, b| a.0.cmp(&b.0));
    files.sort();

    if dirs.is_empty() && files.is_empty() {
        return None;
    }

    let mut lines = vec!["Layout (2 levels):".to_owned()];
    let mut count = 0usize;
    for (dir_name, dir_path) in &dirs {
        if count >= 20 {
            break;
        }
        count += 1;
        let mut children = Vec::new();
        if let Ok(sub_rd) = fs::read_dir(dir_path) {
            for sub in sub_rd.flatten() {
                let sub_name = sub.file_name().to_string_lossy().into_owned();
                let Ok(sub_ft) = sub.file_type() else {
                    continue;
                };
                if sub_ft.is_dir() {
                    if IGNORED_DIRS.contains(&sub_name.as_str()) {
                        continue;
                    }
                    children.push(format!("{sub_name}/"));
                } else {
                    if IGNORED_LAYOUT_FILES.contains(&sub_name.as_str()) {
                        continue;
                    }
                    children.push(sub_name);
                }
            }
        }
        children.sort();
        if children.is_empty() {
            lines.push(format!("  {dir_name}/"));
        } else {
            let shown: Vec<&str> = children.iter().take(6).map(String::as_str).collect();
            let extra = children.len().saturating_sub(shown.len());
            if extra > 0 {
                lines.push(format!("  {dir_name}/ ({}, +{extra})", shown.join(", ")));
            } else {
                lines.push(format!("  {dir_name}/ ({})", shown.join(", ")));
            }
        }
    }
    for f in &files {
        if count >= 20 {
            break;
        }
        count += 1;
        lines.push(format!("  {f}"));
    }

    Some(lines.join("\n"))
}

/// Discover nested `AGENTS.md` files at depth 1..=4 (waiving file-level gitignore while
/// pruning heavy ignored directories), matching upstream `crates/natives/src/workspace.rs`.
fn collect_nested_agents_md(workspace_dir: &Path) -> Option<String> {
    let deadline = Instant::now() + Duration::from_millis(NESTED_AGENTS_TIMEOUT_MS);
    let mut found: Vec<String> = Vec::new();
    let mut stack: Vec<(PathBuf, usize, String)> = vec![(workspace_dir.to_path_buf(), 0, String::new())];

    while let Some((dir, depth, rel_prefix)) = stack.pop() {
        if Instant::now() >= deadline || found.len() >= 12 {
            break;
        }
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        let mut subdirs: Vec<(String, PathBuf)> = Vec::new();
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_file() && depth >= 1 && name == "AGENTS.md" {
                let rel = if rel_prefix.is_empty() {
                    name
                } else {
                    format!("{rel_prefix}/{name}")
                };
                found.push(rel);
                if found.len() >= 12 {
                    break;
                }
            } else if ft.is_dir() && depth < 4 && !name.starts_with('.') && !IGNORED_DIRS.contains(&name.as_str()) {
                subdirs.push((name, entry.path()));
            }
        }
        subdirs.sort_by(|a, b| b.0.cmp(&a.0));
        for (name, path) in subdirs {
            let next_prefix = if rel_prefix.is_empty() {
                name
            } else {
                format!("{rel_prefix}/{name}")
            };
            stack.push((path, depth + 1, next_prefix));
        }
    }

    if found.is_empty() {
        return None;
    }
    found.sort();
    Some(format!("Scoped AGENTS.md: {}", found.join(", ")))
}

fn collect_project_memory_summary(workspace_dir: &Path) -> Option<String> {
    let summary = memory::top_project_memories_summary(workspace_dir, 4);
    if summary.items.is_empty() && summary.stale_count == 0 {
        return None;
    }
    let mut lines = vec!["Memory:".to_owned()];
    let mut shown_stale = 0usize;
    for b in summary.items {
        if b.stale {
            shown_stale += 1;
        }
        let stale_tag = if b.stale { " [stale]" } else { "" };
        if b.snippet.is_empty() {
            lines.push(format!("  - [{}] {}{}", b.kind, b.title, stale_tag));
        } else {
            lines.push(format!(
                "  - [{}] {}{}: {}",
                b.kind, b.title, stale_tag, b.snippet
            ));
        }
    }
    let hidden_stale = summary.stale_count.saturating_sub(shown_stale);
    if hidden_stale > 0 {
        lines.push(format!(
            "  (+{hidden_stale} stale memories; run memory(action=\"audit\") to refresh or prune)"
        ));
    }
    Some(lines.join("\n"))
}

fn detect_oversized_rule_notice(workspace_dir: &Path) -> Option<String> {
    let mut candidates: Vec<String> = WORKSPACE_RULE_FILES
        .iter()
        .map(|s| (*s).to_owned())
        .collect();

    for rel_dir in WORKSPACE_RULE_DIRS {
        let dir = workspace_dir.join(rel_dir);
        if let Ok(rd) = fs::read_dir(&dir) {
            let mut md_files: Vec<String> = rd
                .flatten()
                .filter_map(|e| {
                    let ft = e.file_type().ok()?;
                    if !ft.is_file() {
                        return None;
                    }
                    let name = e.file_name().to_string_lossy().into_owned();
                    name.to_ascii_lowercase()
                        .ends_with(".md")
                        .then(|| format!("{rel_dir}/{name}"))
                })
                .collect();
            md_files.sort();
            candidates.extend(md_files.into_iter().take(16));
        }
    }

    let mut oversized: Vec<(String, u64)> = Vec::new();
    for rel in candidates {
        if let Ok(meta) = fs::metadata(workspace_dir.join(&rel))
            && meta.is_file()
            && meta.len() > ANTIGRAVITY_RULE_MAX_BYTES
        {
            oversized.push((rel, meta.len()));
        }
    }
    if oversized.is_empty() {
        return None;
    }
    oversized.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let (top_path, top_bytes) = &oversized[0];
    let size_kb = (*top_bytes as f64) / 1024.0;
    let extra = if oversized.len() > 1 {
        format!(" (+{} more)", oversized.len() - 1)
    } else {
        String::new()
    };
    Some(format!(
        "[omp-toolkit rule-limit] {top_path} is {size_kb:.1}KB (>24KB Antigravity cap{extra}; tail may be truncated — read via read_file if needed)."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command as StdCommand;

    #[tokio::test]
    async fn resolves_workspace_and_builds_bounded_snapshot_with_rule_warning() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().canonicalize().unwrap();
        fs::create_dir_all(ws.join("src")).unwrap();
        fs::write(ws.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        fs::write(ws.join("src/main.rs"), "fn main() {}\n").unwrap();
        fs::write(ws.join("AGENTS.md"), "a".repeat(25_500)).unwrap();

        // Initialize a minimal git repo so git summary is populated
        let _ = StdCommand::new("git").arg("init").current_dir(&ws).output();
        let _ = StdCommand::new("git")
            .args(["config", "user.email", "test@example.com"])
            .current_dir(&ws)
            .output();
        let _ = StdCommand::new("git")
            .args(["config", "user.name", "Test"])
            .current_dir(&ws)
            .output();
        let _ = StdCommand::new("git")
            .args(["add", "Cargo.toml"])
            .current_dir(&ws)
            .output();
        let _ = StdCommand::new("git")
            .args(["commit", "-m", "initial commit"])
            .current_dir(&ws)
            .output();

        let payload = json!({
            "workspacePaths": [ws],
            "cwd": "/tmp"
        });
        let resp = build_hook_response_from_json(&payload.to_string(), None).await;
        let msg = resp["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .expect("systemMessage present");
        assert!(msg.contains("[omp-toolkit startup snapshot]"), "{msg}");
        assert!(msg.contains("Cargo.toml"), "{msg}");
        assert!(msg.contains("src/"), "{msg}");
        assert!(msg.contains("[omp-toolkit rule-limit] AGENTS.md"), "{msg}");
        assert!(msg.len() <= MAX_SNAPSHOT_BYTES, "len {} > {MAX_SNAPSHOT_BYTES}", msg.len());
    }

    #[tokio::test]
    async fn ignores_plugin_dir_cwd_and_handles_invalid_json_safely() {
        let bad = build_hook_response_from_json("not-json", None).await;
        assert_eq!(bad, json!({}));

        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().canonicalize().unwrap();
        fs::write(ws.join("package.json"), "{}").unwrap();

        let plugin_cwd = ws.join(".gemini/config/plugins/omp-toolkit");
        fs::create_dir_all(&plugin_cwd).unwrap();
        let payload = json!({
            "workspacePaths": [ws],
            "cwd": plugin_cwd,
        });
        let resolved = resolve_workspace(&payload, None).unwrap();
        assert_eq!(resolved, ws);
    }

    #[tokio::test]
    async fn discovers_nested_agents_md_and_stays_within_snapshot_budget() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().canonicalize().unwrap();
        fs::create_dir_all(ws.join("packages/core")).unwrap();
        fs::create_dir_all(ws.join("node_modules/ignored_pkg")).unwrap();
        fs::write(ws.join("packages/core/AGENTS.md"), "# Core rules\n").unwrap();
        fs::write(ws.join("node_modules/ignored_pkg/AGENTS.md"), "# Should be pruned\n").unwrap();
        fs::write(ws.join("Cargo.toml"), "[package]\nname = \"mono\"\n").unwrap();

        let snap = build_workspace_snapshot(&ws).await.expect("snapshot");
        assert!(snap.contains("packages/core/AGENTS.md"), "{snap}");
        assert!(!snap.contains("node_modules"), "{snap}");
        assert!(snap.len() <= MAX_SNAPSHOT_BYTES);
    }

    #[tokio::test]
    async fn layout_ignores_cache_and_runtime_noise_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().canonicalize().unwrap();
        fs::create_dir_all(ws.join(".agents/skills")).unwrap();
        fs::create_dir_all(ws.join(".cocoindex_code/db")).unwrap();
        fs::create_dir_all(ws.join(".migration-runtime/run1")).unwrap();
        fs::create_dir_all(ws.join("src")).unwrap();
        fs::write(ws.join(".DS_Store"), "junk").unwrap();
        fs::write(ws.join("src/.DS_Store"), "junk").unwrap();
        fs::write(ws.join("src/main.rs"), "fn main() {}\n").unwrap();
        fs::write(ws.join("Makefile"), "all:\n").unwrap();

        let snap = build_workspace_snapshot(&ws).await.expect("snapshot");
        assert!(snap.contains(".agents/"), "{snap}");
        assert!(snap.contains("src/"), "{snap}");
        assert!(!snap.contains(".DS_Store"), "{snap}");
        assert!(!snap.contains(".cocoindex_code"), "{snap}");
        assert!(!snap.contains(".migration-runtime"), "{snap}");
    }

    #[test]
    fn pre_invocation_recalls_once_per_prompt_and_dedups_within_turn() {
        let _guard = crate::memory::MEMORY_ENV_LOCK.lock().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("repo");
        fs::create_dir_all(ws.join("src")).unwrap();
        fs::write(ws.join("src/billing.rs"), "pub fn calc_tax() {}\n").unwrap();
        let ws = ws.canonicalize().unwrap();

        let mem_db = tmp.path().join("mem.sqlite");
        let state_dir = tmp.path().join("hook_state");
        unsafe {
            env::set_var("OMP_MEMORY_DB", &mem_db);
            env::set_var("OMP_HOOK_STATE_DIR", &state_dir);
        }

        memory::execute(memory::MemoryInput {
            action: "retain".into(),
            root: Some(ws.clone()),
            scope: Some("project".into()),
            title: Some("Billing Tax Invariant".into()),
            content: Some("calc_tax must round currency half-up.".into()),
            kind: Some("architecture".into()),
            files: Some(vec!["src/billing.rs".into()]),
            importance: Some(0.95),
            ..Default::default()
        })
        .unwrap();

        let p1 = json!({
            "conversationId": "conv-1",
            "workspacePaths": [ws],
            "lastUserInput": "Check billing tax rounding logic"
        })
        .to_string();

        // 1st invocation for this prompt recalls memory automatically.
        let r1 = build_pre_invocation_response_from_json(&p1, None);
        let msg = r1["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .expect("auto-memory injected");
        assert!(msg.contains("[omp-toolkit auto-memory]"), "{msg}");
        assert!(msg.contains("Billing Tax Invariant"), "{msg}");
        assert!(msg.len() <= MAX_PRE_INVOCATION_BYTES);

        // 2nd invocation inside the same turn (identical prompt) dedups to `{}`.
        let r2 = build_pre_invocation_response_from_json(&p1, None);
        assert_eq!(r2, json!({}));

        // New unrelated user message returns `{}`.
        let p2 = json!({
            "conversationId": "conv-1",
            "workspacePaths": [ws],
            "lastUserInput": "好的继续"
        })
        .to_string();
        assert_eq!(build_pre_invocation_response_from_json(&p2, None), json!({}));

        // New matching user message in the same conversation recalls again.
        let p3 = json!({
            "conversationId": "conv-1",
            "workspacePaths": [ws],
            "lastUserInput": "Fix billing tax rounding edge case"
        })
        .to_string();
        let r3 = build_pre_invocation_response_from_json(&p3, None);
        assert!(r3["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .is_some_and(|s| s.contains("Billing Tax Invariant")));

        // Distinct conversations are sharded independently without clobbering each other.
        let p_other = json!({
            "conversationId": "conv-2",
            "workspacePaths": [ws],
            "lastUserInput": "Check billing tax rounding logic"
        })
        .to_string();
        assert!(build_pre_invocation_response_from_json(&p_other, None)["injectSteps"][0]
            ["systemMessage"]["systemMessage"]
            .as_str()
            .is_some_and(|s| s.contains("Billing Tax Invariant")));
        assert_eq!(build_pre_invocation_response_from_json(&p3, None), json!({}));
        assert_eq!(build_pre_invocation_response_from_json(&p_other, None), json!({}));

        unsafe {
            env::remove_var("OMP_MEMORY_DB");
            env::remove_var("OMP_HOOK_STATE_DIR");
        }
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn session_start_demotes_stale_memories_and_shows_audit_hint() {
        let _guard = crate::memory::MEMORY_ENV_LOCK.lock().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("repo");
        fs::create_dir_all(ws.join("src")).unwrap();
        fs::write(ws.join("src/a.rs"), "fn a() {}\n").unwrap();
        fs::write(ws.join("src/b.rs"), "fn b() {}\n").unwrap();
        fs::write(ws.join("src/c.rs"), "fn c() {}\n").unwrap();
        fs::write(ws.join("src/fresh.rs"), "fn fresh() {}\n").unwrap();
        let ws = ws.canonicalize().unwrap();

        let mem_db = tmp.path().join("ss_mem.sqlite");
        unsafe {
            env::set_var("OMP_MEMORY_DB", &mem_db);
        }

        for (title, file) in [
            ("Stale Note A", "src/a.rs"),
            ("Stale Note B", "src/b.rs"),
            ("Stale Note C", "src/c.rs"),
        ] {
            memory::execute(memory::MemoryInput {
                action: "retain".into(),
                root: Some(ws.clone()),
                title: Some(title.into()),
                content: Some("old info".into()),
                kind: Some("architecture".into()),
                files: Some(vec![file.into()]),
                importance: Some(0.95),
                ..Default::default()
            })
            .unwrap();
        }
        memory::execute(memory::MemoryInput {
            action: "retain".into(),
            root: Some(ws.clone()),
            title: Some("Fresh Pitfall".into()),
            content: Some("keep this invariant".into()),
            kind: Some("pitfall".into()),
            files: Some(vec!["src/fresh.rs".into()]),
            importance: Some(0.7),
            ..Default::default()
        })
        .unwrap();

        fs::write(ws.join("src/a.rs"), "fn a_v2() {}\n").unwrap();
        fs::write(ws.join("src/b.rs"), "fn b_v2() {}\n").unwrap();
        fs::write(ws.join("src/c.rs"), "fn c_v2() {}\n").unwrap();

        let snap = build_workspace_snapshot(&ws).await.expect("snapshot");
        assert!(snap.contains("Fresh Pitfall"), "{snap}");
        assert!(
            snap.contains("(+2 stale memories; run memory(action=\"audit\") to refresh or prune)"),
            "{snap}"
        );
        assert!(snap.len() <= MAX_SNAPSHOT_BYTES);

        unsafe {
            env::remove_var("OMP_MEMORY_DB");
        }
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn session_start_includes_verified_commands_and_post_turn_consolidates_silently() {
        let _guard = crate::memory::MEMORY_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::experience::clear_in_memory_state();
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("repo");
        fs::create_dir_all(ws.join("src")).unwrap();
        fs::write(ws.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        fs::write(ws.join("src/a.rs"), "pub fn a() {}\n").unwrap();
        fs::write(ws.join("src/b.rs"), "pub fn b() {}\n").unwrap();
        let ws = ws.canonicalize().unwrap();

        let mem_db = tmp.path().join("exp_mem.sqlite");
        let state_dir = tmp.path().join("hook_state");
        unsafe {
            env::set_var("OMP_MEMORY_DB", &mem_db);
            env::set_var("OMP_HOOK_STATE_DIR", &state_dir);
            env::remove_var("OMP_DISABLE_AUTO_EXPERIENCE");
        }

        // Trigger Rule-of-Two verified command
        for _ in 0..2 {
            crate::experience::observe_shell_outcome(
                &ws,
                "cargo clippy",
                Some(101),
                false,
                "error: vendored crate warning",
            );
            crate::experience::observe_shell_outcome(
                &ws,
                "cargo clippy --no-deps",
                Some(0),
                false,
                "ok",
            );
        }

        let snap = build_workspace_snapshot(&ws).await.expect("snapshot");
        assert!(snap.contains("Verified: cargo clippy=`cargo clippy --no-deps`"), "{snap}");
        assert!(snap.len() <= MAX_SNAPSHOT_BYTES);

        // Create mock transcript.jsonl with 2 co-edited files inside ws
        let transcript = tmp.path().join("transcript.jsonl");
        let line1 = json!({
            "step_index": 1,
            "tool_calls": [
                {"name": "edit_file", "args": {"Path": ws.join("src/a.rs").to_string_lossy()}},
                {"name": "write_file", "args": {"Path": ws.join("src/b.rs").to_string_lossy()}}
            ]
        });
        fs::write(&transcript, format!("{line1}\n")).unwrap();

        // Non-NO_TOOL_CALL termination is skipped cleanly and returns {}
        let skip_payload = json!({
            "conversationId": "conv-pt",
            "workspacePaths": [ws],
            "transcriptPath": transcript,
            "terminationReason": "CANCELLED"
        });
        assert_eq!(build_post_turn_from_json(&skip_payload.to_string(), None), json!({}));
        assert!(crate::experience::file_priors(&ws).is_empty());

        // Normal turn end harvests co-edits and always returns {}
        let ok_payload = json!({
            "conversationId": "conv-pt",
            "workspacePaths": [ws],
            "transcriptPath": transcript,
            "terminationReason": "NO_TOOL_CALL",
            "continuationActive": false
        });
        assert_eq!(build_post_turn_from_json(&ok_payload.to_string(), None), json!({}));
        let priors = crate::experience::file_priors(&ws);
        assert!(priors.contains_key("src/a.rs"), "{priors:?}");
        assert!(priors.contains_key("src/b.rs"), "{priors:?}");

        unsafe {
            env::remove_var("OMP_MEMORY_DB");
            env::remove_var("OMP_HOOK_STATE_DIR");
        }
        crate::experience::clear_in_memory_state();
    }
}
