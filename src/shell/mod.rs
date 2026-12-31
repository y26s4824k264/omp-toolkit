//! Full-power cross-platform persistent & batch shell tool backed by Oh My Pi's
//! embedded Bash 5.3 / Zsh 5.9 engine (`omp-shell`), in-process coreutils
//! (`omp-builtins`), automatic `omp-shell::minimizer` compression, AST destructive-
//! command guard (`analyze_approval`), and ≤8.5 KB inline output budgeting.

use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use futures::future::join_all;
use omp_shell::{
    ApprovalDialect, Shell, ShellExecuteOptions, ShellOptions, ShellRunOptions, analyze_approval,
    cancel::{AbortReason, AbortToken, CancelToken},
    execute_shell,
    minimizer::MinimizerOptions,
};
use omp_vfs::Fs;
use rmcp::schemars::{self, JsonSchema};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    process::Command as TokioCommand,
    sync::{Mutex, Semaphore},
    task::JoinHandle,
};

use crate::{
    output_budget::{DEFAULT_INLINE_MAX_BYTES, truncate_or_spill},
    path_guard::resolve_root,
};

const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const MAX_BATCH_COMMANDS: usize = 12;
const MAX_BATCH_CONCURRENCY: usize = 6;
const MAX_RAW_CAPTURE_BYTES: usize = 4 * 1024 * 1024;
const MAX_MCP_SHELL_TIMEOUT_SEC: u64 = 150;
const EXPLICIT_BUSY_WAIT: Duration = Duration::from_secs(2);

struct CancelOnDrop(Option<AbortToken>);

impl CancelOnDrop {
    fn new(token: AbortToken) -> Self {
        Self(Some(token))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(token) = self.0.take() {
            token.abort(AbortReason::Signal);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ShellKey {
    root: PathBuf,
    session_id: String,
}

struct PooledShell {
    shell: Arc<Shell>,
    initialized: Arc<AtomicBool>,
    busy: Arc<Mutex<()>>,
    last_used: Instant,
    idle_timeout: Duration,
}

#[derive(Debug, Clone)]
pub struct ActiveShellInfo {
    pub session_id: String,
    pub root: PathBuf,
    pub idle_secs: u64,
    pub live_background_jobs: u32,
}

#[derive(Default)]
pub struct ShellPool {
    sessions: Mutex<HashMap<ShellKey, PooledShell>>,
}

impl ShellPool {
    pub fn new() -> Self {
        Self::default()
    }

    async fn get_or_create(
        &self,
        root: &Path,
        session_id: &str,
    ) -> (Arc<Shell>, Arc<AtomicBool>, Arc<Mutex<()>>) {
        let key = ShellKey {
            root: root.to_path_buf(),
            session_id: session_id.to_owned(),
        };
        let mut guard = self.sessions.lock().await;
        if let Some(entry) = guard.get_mut(&key) {
            entry.last_used = Instant::now();
            return (
                Arc::clone(&entry.shell),
                Arc::clone(&entry.initialized),
                Arc::clone(&entry.busy),
            );
        }

        let shell = Arc::new(Shell::new(Some(ShellOptions {
            minimizer: Some(MinimizerOptions {
                enabled: Some(true),
                ..MinimizerOptions::default()
            }),
            filesystem: Fs::native(),
            ..ShellOptions::default()
        })));
        let initialized = Arc::new(AtomicBool::new(false));
        let busy = Arc::new(Mutex::new(()));
        guard.insert(
            key,
            PooledShell {
                shell: Arc::clone(&shell),
                initialized: Arc::clone(&initialized),
                busy: Arc::clone(&busy),
                last_used: Instant::now(),
                idle_timeout: DEFAULT_IDLE_TIMEOUT,
            },
        );
        (shell, initialized, busy)
    }

    pub async fn list_sessions(&self) -> Vec<ActiveShellInfo> {
        let snapshot: Vec<(ShellKey, Arc<Shell>, u64)> = {
            let guard = self.sessions.lock().await;
            let now = Instant::now();
            guard
                .iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        Arc::clone(&v.shell),
                        now.saturating_duration_since(v.last_used).as_secs(),
                    )
                })
                .collect()
        };
        let mut out = Vec::with_capacity(snapshot.len());
        for (k, shell, idle_secs) in snapshot {
            let live_background_jobs = shell.live_background_job_count().await;
            out.push(ActiveShellInfo {
                session_id: k.session_id,
                root: k.root,
                idle_secs,
                live_background_jobs,
            });
        }
        out
    }

    pub async fn close_session(&self, root: &Path, session_id: &str) -> bool {
        let key = ShellKey {
            root: root.to_path_buf(),
            session_id: session_id.to_owned(),
        };
        let removed = self.sessions.lock().await.remove(&key);
        if let Some(entry) = removed {
            entry.shell.abort().await;
            true
        } else {
            false
        }
    }

    pub async fn reap_idle(&self) -> usize {
        let expired: Vec<Arc<Shell>> = {
            let mut guard = self.sessions.lock().await;
            let now = Instant::now();
            let keys: Vec<ShellKey> = guard
                .iter()
                .filter_map(|(k, v)| {
                    (now.saturating_duration_since(v.last_used) >= v.idle_timeout)
                        .then_some(k.clone())
                })
                .collect();
            keys.into_iter()
                .filter_map(|k| guard.remove(&k).map(|v| v.shell))
                .collect()
        };
        let count = expired.len();
        for shell in expired {
            shell.abort().await;
        }
        count
    }

    pub fn spawn_idle_reaper(self: &Arc<Self>, interval: Duration) -> JoinHandle<()> {
        let pool = Arc::clone(self);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await;
            loop {
                ticker.tick().await;
                pool.reap_idle().await;
            }
        })
    }

    pub async fn shutdown_all(&self) {
        let shells: Vec<Arc<Shell>> = {
            let mut guard = self.sessions.lock().await;
            guard.drain().map(|(_, v)| v.shell).collect()
        };
        futures::future::join_all(shells.into_iter().map(|shell| async move {
            shell.abort().await;
        }))
        .await;
    }
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[schemars(inline)]
pub struct BatchShellItem {
    /// Optional label.
    #[serde(alias = "label", alias = "id")]
    pub name: Option<String>,
    /// Shell command.
    #[serde(alias = "cmd")]
    pub command: String,
    /// Working directory override.
    pub cwd: Option<PathBuf>,
    /// Timeout seconds (1..=150).
    pub timeout_sec: Option<u64>,
    /// Optional per-command inline byte cap (250..=32000).
    pub max_bytes: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ShellInput {
    /// `run` (default), `sessions`, `reset`, `close`.
    pub action: Option<String>,
    /// Absolute project root.
    pub root: PathBuf,
    /// Command to run in persistent session.
    pub command: Option<String>,
    /// Batch: 1..=12 concurrent `[{command, cwd?, name?, timeout_sec?}]`.
    pub commands: Option<Vec<BatchShellItem>>,
    /// Session ID (default: `"default"`).
    pub session_id: Option<String>,
    /// Working directory inside `root`.
    pub cwd: Option<PathBuf>,
    /// Extra environment variables.
    pub env: Option<HashMap<String, String>>,
    /// Timeout seconds (1..=150, default: 60; use native run_command for >150s).
    pub timeout_sec: Option<u64>,
    /// Auto-minimize output (default: true).
    pub minimize: Option<bool>,
    /// Inline byte cap (500..=32000, default: 8500).
    pub max_bytes: Option<usize>,
    /// Allow destructive commands (default: false).
    pub allow_destructive: Option<bool>,
    /// Report Git `changed_files` (default: false).
    pub track_changes: Option<bool>,
}

/// Execute a persistent or batch shell request via `omp-shell`.
pub async fn execute(pool: &ShellPool, input: ShellInput) -> Result<Value> {
    let root = resolve_root(&input.root)?;
    let action = input
        .action
        .as_deref()
        .unwrap_or("run")
        .trim()
        .to_ascii_lowercase();
    let explicit_session = input
        .session_id
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());
    let session_id = input
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("default")
        .to_owned();

    match action.as_str() {
        "sessions" => {
            let sessions: Vec<Value> = pool
                .list_sessions()
                .await
                .into_iter()
                .map(|s| {
                    json!({
                        "session_id": s.session_id,
                        "root": s.root,
                        "idle_secs": s.idle_secs,
                        "live_background_jobs": s.live_background_jobs,
                    })
                })
                .collect();
            return Ok(json!({ "sessions": sessions }));
        }
        "reset" => {
            let existed = pool.close_session(&root, &session_id).await;
            return Ok(json!({
                "status": "reset",
                "session_id": session_id,
                "existed": existed,
            }));
        }
        "close" => {
            let existed = pool.close_session(&root, &session_id).await;
            return Ok(json!({
                "status": "closed",
                "session_id": session_id,
                "existed": existed,
            }));
        }
        "run" => {}
        other => bail!("unsupported shell action '{other}'; expected run, sessions, reset, or close"),
    }

    let minimize = input.minimize.unwrap_or(true);
    let allow_destructive = input.allow_destructive.unwrap_or(false);
    let max_bytes = input
        .max_bytes
        .unwrap_or(DEFAULT_INLINE_MAX_BYTES)
        .clamp(500, 32_000);
    let requested_timeout_sec = input.timeout_sec.unwrap_or(60);
    let default_timeout_sec = requested_timeout_sec.clamp(1, MAX_MCP_SHELL_TIMEOUT_SEC);
    let track_changes = input.track_changes.unwrap_or(false);

    if let Some(batch) = input.commands {
        ensure!(
            !batch.is_empty() && batch.len() <= MAX_BATCH_COMMANDS,
            "commands batch must contain between 1 and {MAX_BATCH_COMMANDS} entries"
        );
        return run_batch(
            &root,
            batch,
            input.env,
            default_timeout_sec,
            minimize,
            max_bytes,
            allow_destructive,
            track_changes,
        )
        .await;
    }

    let command = input
        .command
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .context("shell `run` requires `command` or `commands`")?
        .to_owned();

    if !allow_destructive {
        check_destructive_command(&command)?;
    }

    let before_git = if track_changes {
        snapshot_git_status(&root).await
    } else {
        None
    };

    let (shell, initialized, busy) = pool.get_or_create(&root, &session_id).await;
    let timeout_ms = u32::try_from(default_timeout_sec * 1000).unwrap_or(u32::MAX);

    let busy_guard = match Arc::clone(&busy).try_lock_owned() {
        Ok(guard) => guard,
        Err(_) if !explicit_session => {
            let ephemeral_cwd = match input.cwd {
                Some(ref rel) => resolve_cwd_in_root(&root, rel)?.display().to_string(),
                None => root.display().to_string(),
            };
            let (tx, rx) = flume::unbounded::<String>();
            let drain_task = tokio::spawn(async move { drain_chunks(rx).await });
            let mut cancel_token = CancelToken::new(Some(timeout_ms));
            let mut abort_guard = CancelOnDrop::new(cancel_token.emplace_abort_token());
            let exec_cwd = ephemeral_cwd.clone();
            let exec_cmd = command.clone();
            let exec_env = input.env;
            let exec_task = tokio::spawn(async move {
                execute_shell(
                    ShellExecuteOptions {
                        command: exec_cmd,
                        cwd: Some(exec_cwd),
                        env: exec_env,
                        timeout_ms: Some(timeout_ms),
                        minimizer: minimize.then(|| MinimizerOptions {
                            enabled: Some(true),
                            ..MinimizerOptions::default()
                        }),
                        filesystem: Fs::native(),
                        ..ShellExecuteOptions::default()
                    },
                    Some(tx),
                    cancel_token,
                )
                .await
            });
            let exec_res = exec_task
                .await
                .map_err(|e| anyhow::anyhow!("ephemeral shell task failed: {e}"))??;
            abort_guard.disarm();

            let raw_output = drain_task.await.unwrap_or_default();
            let (chosen_text, minimized_filter, input_bytes) = if minimize
                && let Some(ref m) = exec_res.minimized
            {
                (
                    m.text.clone(),
                    Some(m.filter.clone()),
                    m.input_bytes as usize,
                )
            } else {
                let len = raw_output.len();
                (raw_output, None, len)
            };

            let budgeted = truncate_or_spill(&chosen_text, max_bytes, "shell-ephemeral");
            let changed_files = if let Some(before) = before_git {
                snapshot_git_status(&root)
                    .await
                    .map(|after| diff_git_status(&before, &after))
            } else {
                None
            };

            let mut note = String::from(
                "default session was busy; executed in an isolated ephemeral shell to avoid blocking",
            );
            if exec_res.timed_out {
                if requested_timeout_sec > MAX_MCP_SHELL_TIMEOUT_SEC {
                    note.push_str(
                        "; timeout capped at 150s to stay within MCP 180s RPC deadline; use native run_command for longer jobs",
                    );
                } else if budgeted.text.is_empty() {
                    note.push_str(&format!(
                        "; command timed out after {default_timeout_sec}s with no flushed output (process may buffer stdout/stderr or need more time; raise timeout_sec up to 150 or use native run_command for >150s jobs)"
                    ));
                }
            }
            let mut payload = json!({
                "session_id": "ephemeral",
                "exit_code": exec_res.exit_code,
                "timed_out": exec_res.timed_out,
                "cancelled": false,
                "working_dir": ephemeral_cwd,
                "moved_cwd": false,
                "minimized_filter": minimized_filter,
                "input_bytes": input_bytes,
                "output_bytes": budgeted.text.len(),
                "truncated": budgeted.truncated,
                "output": budgeted.text,
                "note": note,
            });
            if let Some(spill) = budgeted.spill_path {
                payload["spill_path"] = json!(spill);
            }
            if let Some(changed) = changed_files {
                payload["changed_files"] = json!(changed);
            }
            if let Some(hint) = crate::experience::observe_shell_outcome(
                &root,
                &command,
                exec_res.exit_code,
                exec_res.timed_out,
                &chosen_text,
            ) {
                payload["experience_hint"] = json!(hint);
            }
            return Ok(payload);
        }
        Err(_) => match tokio::time::timeout(EXPLICIT_BUSY_WAIT, Arc::clone(&busy).lock_owned()).await
        {
            Ok(guard) => guard,
            Err(_) => bail!(
                "shell session '{session_id}' is busy running another command; pass a distinct `session_id` or retry shortly"
            ),
        },
    };

    let first_run = !initialized.swap(true, Ordering::SeqCst);
    let effective_cwd = match input.cwd {
        Some(ref rel) => Some(resolve_cwd_in_root(&root, rel)?.display().to_string()),
        None if first_run => Some(root.display().to_string()),
        None => None,
    };
    let fallback_wd = effective_cwd
        .clone()
        .unwrap_or_else(|| root.display().to_string());

    let (tx, rx) = flume::unbounded::<String>();
    let drain_task = tokio::spawn(async move { drain_chunks(rx).await });

    let mut cancel_token = CancelToken::new(Some(timeout_ms));
    let mut abort_guard = CancelOnDrop::new(cancel_token.emplace_abort_token());
    let cmd_for_exp = command.clone();
    let run_task = tokio::spawn(async move {
        let _busy_guard = busy_guard;
        shell
            .run(
                ShellRunOptions {
                    command,
                    cwd: effective_cwd,
                    env: input.env,
                    timeout_ms: Some(timeout_ms),
                    ..ShellRunOptions::default()
                },
                Some(tx),
                cancel_token,
            )
            .await
    });
    let run_res = run_task
        .await
        .map_err(|e| anyhow::anyhow!("shell task failed: {e}"))??;
    abort_guard.disarm();

    let raw_output = drain_task.await.unwrap_or_default();
    let (chosen_text, minimized_filter, input_bytes) = if minimize
        && let Some(ref m) = run_res.minimized
    {
        (
            m.text.clone(),
            Some(m.filter.clone()),
            m.input_bytes as usize,
        )
    } else {
        let len = raw_output.len();
        (raw_output, None, len)
    };

    let budgeted = truncate_or_spill(&chosen_text, max_bytes, &format!("shell-{session_id}"));
    let changed_files = if let Some(before) = before_git {
        snapshot_git_status(&root)
            .await
            .map(|after| diff_git_status(&before, &after))
    } else {
        None
    };

    let working_dir = run_res
        .working_dir
        .or_else(|| run_res.timed_out.then_some(fallback_wd));
    let mut payload = json!({
        "session_id": session_id,
        "exit_code": run_res.exit_code,
        "timed_out": run_res.timed_out,
        "cancelled": run_res.cancelled,
        "working_dir": working_dir,
        "moved_cwd": run_res.moved_cwd,
        "minimized_filter": minimized_filter,
        "input_bytes": input_bytes,
        "output_bytes": budgeted.text.len(),
        "truncated": budgeted.truncated,
        "output": budgeted.text,
    });
    if let Some(spill) = budgeted.spill_path {
        payload["spill_path"] = json!(spill);
    }
    if let Some(changed) = changed_files {
        payload["changed_files"] = json!(changed);
    }
    if let Some(hint) = crate::experience::observe_shell_outcome(
        &root,
        &cmd_for_exp,
        run_res.exit_code,
        run_res.timed_out,
        &chosen_text,
    ) {
        payload["experience_hint"] = json!(hint);
    }
    if run_res.timed_out {
        if requested_timeout_sec > MAX_MCP_SHELL_TIMEOUT_SEC {
            payload["note"] = json!(
                "timeout capped at 150s to stay within MCP 180s RPC deadline; use native run_command for longer jobs"
            );
        } else if budgeted.text.is_empty() {
            payload["note"] = json!(format!(
                "command timed out after {default_timeout_sec}s with no flushed output (process may buffer stdout/stderr or need more time; raise timeout_sec up to 150 or use native run_command for >150s jobs)"
            ));
        }
    }
    Ok(payload)
}

#[allow(clippy::too_many_arguments)]
async fn run_batch(
    root: &Path,
    items: Vec<BatchShellItem>,
    shared_env: Option<HashMap<String, String>>,
    default_timeout_sec: u64,
    minimize: bool,
    max_bytes: usize,
    allow_destructive: bool,
    track_changes: bool,
) -> Result<Value> {
    if !allow_destructive {
        for item in &items {
            check_destructive_command(&item.command)?;
        }
    }

    let before_git = if track_changes {
        snapshot_git_status(root).await
    } else {
        None
    };

    let sem = Arc::new(Semaphore::new(MAX_BATCH_CONCURRENCY));
    let per_item_budget = (max_bytes.saturating_sub(items.len() * 180) / items.len().max(1)).max(250);
    let root_buf = root.to_path_buf();

    let tasks = items.into_iter().enumerate().map(|(idx, item)| {
        let sem = Arc::clone(&sem);
        let root_buf = root_buf.clone();
        let env = shared_env.clone();
        async move {
            let _permit = sem.acquire_owned().await.ok();
            let label = item
                .name
                .clone()
                .unwrap_or_else(|| format!("cmd-{}", idx + 1));
            let cwd = match item.cwd {
                Some(ref rel) => match resolve_cwd_in_root(&root_buf, rel) {
                    Ok(p) => p.display().to_string(),
                    Err(e) => {
                        return json!({
                            "name": label,
                            "command": item.command,
                            "exit_code": Value::Null,
                            "error": format!("{e:#}"),
                        });
                    }
                },
                None => root_buf.display().to_string(),
            };
            let timeout_sec = item
                .timeout_sec
                .unwrap_or(default_timeout_sec)
                .clamp(1, MAX_MCP_SHELL_TIMEOUT_SEC);
            let timeout_ms = u32::try_from(timeout_sec * 1000).unwrap_or(u32::MAX);
            let (tx, rx) = flume::unbounded::<String>();
            let drain_task = tokio::spawn(async move { drain_chunks(rx).await });

            let mut cancel_token = CancelToken::new(Some(timeout_ms));
            let mut abort_guard = CancelOnDrop::new(cancel_token.emplace_abort_token());
            let exec_cmd = item.command.clone();
            let exec_task = tokio::spawn(async move {
                execute_shell(
                    ShellExecuteOptions {
                        command: exec_cmd,
                        cwd: Some(cwd),
                        env,
                        timeout_ms: Some(timeout_ms),
                        minimizer: minimize.then(|| MinimizerOptions {
                            enabled: Some(true),
                            ..MinimizerOptions::default()
                        }),
                        filesystem: Fs::native(),
                        ..ShellExecuteOptions::default()
                    },
                    Some(tx),
                    cancel_token,
                )
                .await
            });
            let exec_res = match exec_task.await {
                Ok(res) => res,
                Err(e) => Err(anyhow::anyhow!("batch shell task failed: {e}")),
            };
            abort_guard.disarm();

            let raw_output = drain_task.await.unwrap_or_default();
            match exec_res {
                Ok(res) => {
                    let (chosen, filter, input_bytes) = if minimize
                        && let Some(ref m) = res.minimized
                    {
                        (
                            m.text.clone(),
                            Some(m.filter.clone()),
                            m.input_bytes as usize,
                        )
                    } else {
                        let len = raw_output.len();
                        (raw_output, None, len)
                    };
                    let item_budget = item
                        .max_bytes
                        .map(|b| b.clamp(250, 32_000))
                        .unwrap_or(per_item_budget);
                    let budgeted = truncate_or_spill(&chosen, item_budget, &label);
                    let mut entry = json!({
                        "name": label,
                        "command": item.command,
                        "exit_code": res.exit_code,
                        "timed_out": res.timed_out,
                        "minimized_filter": filter,
                        "input_bytes": input_bytes,
                        "output_bytes": budgeted.text.len(),
                        "truncated": budgeted.truncated,
                        "output": budgeted.text,
                    });
                    if let Some(spill) = budgeted.spill_path {
                        entry["spill_path"] = json!(spill);
                    }
                    entry
                }
                Err(e) => json!({
                    "name": label,
                    "command": item.command,
                    "exit_code": Value::Null,
                    "error": format!("{e:#}"),
                }),
            }
        }
    });

    let results = join_all(tasks).await;
    let all_passed = results.iter().all(|r| r["exit_code"] == json!(0));
    let changed_files = if let Some(before) = before_git {
        snapshot_git_status(root)
            .await
            .map(|after| diff_git_status(&before, &after))
    } else {
        None
    };

    let mut payload = json!({
        "mode": "batch",
        "all_passed": all_passed,
        "count": results.len(),
        "results": results,
    });
    if let Some(changed) = changed_files {
        payload["changed_files"] = json!(changed);
    }
    Ok(payload)
}

async fn drain_chunks(rx: flume::Receiver<String>) -> String {
    let mut buf = String::new();
    let mut dropped_bytes: usize = 0;
    while let Ok(chunk) = rx.recv_async().await {
        if buf.len() + chunk.len() <= MAX_RAW_CAPTURE_BYTES {
            buf.push_str(&chunk);
        } else {
            let remaining = MAX_RAW_CAPTURE_BYTES.saturating_sub(buf.len());
            if remaining > 0 {
                let mut end = remaining.min(chunk.len());
                while end > 0 && !chunk.is_char_boundary(end) {
                    end -= 1;
                }
                buf.push_str(&chunk[..end]);
                dropped_bytes += chunk.len() - end;
            } else {
                dropped_bytes += chunk.len();
            }
        }
    }
    if dropped_bytes > 0 {
        buf.push_str(&format!(
            "\n... [raw capture capped at {MAX_RAW_CAPTURE_BYTES} bytes; {dropped_bytes} extra bytes dropped]"
        ));
    }
    buf
}

fn resolve_cwd_in_root(root: &Path, candidate: &Path) -> Result<PathBuf> {
    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        root.join(candidate)
    };
    let canonical = crate::path_guard::canonicalize_clean(&joined)
        .with_context(|| format!("resolve shell cwd {}", joined.display()))?;
    ensure!(
        canonical.is_dir(),
        "shell cwd is not a directory: {}",
        canonical.display()
    );
    ensure!(
        canonical.starts_with(root),
        "shell cwd escapes project root {}: {}",
        root.display(),
        canonical.display()
    );
    Ok(canonical)
}

/// AST-based safety check using `omp_shell::analyze_approval` to block catastrophic
/// destructive operations unless `allow_destructive: true` is explicitly passed.
pub fn check_destructive_command(command: &str) -> Result<()> {
    let compact: String = command.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.contains(":(){:|:&};:") {
        bail!(
            "Blocked destructive command (fork bomb detected); pass `allow_destructive: true` if intentional"
        );
    }

    let analysis = analyze_approval(command, ApprovalDialect::Bash);
    let mut argvs: Vec<&[String]> = Vec::new();
    if let Some(ref single) = analysis.single {
        argvs.push(&single.argv);
    }
    if let Some(ref chain) = analysis.and_chain {
        for clause in chain {
            if let Some(ref s) = clause.simple {
                argvs.push(&s.argv);
            }
            for stage in &clause.stage_commands {
                argvs.push(stage);
            }
        }
    }

    for argv in argvs {
        if let Some(reason) = destructive_argv_reason(argv) {
            bail!(
                "Blocked destructive command ({reason}); pass `allow_destructive: true` if intentional"
            );
        }
    }

    for segment in &analysis.restriction_segments {
        let tokens: Vec<String> = segment.split_whitespace().map(str::to_owned).collect();
        if let Some(reason) = destructive_argv_reason(&tokens) {
            bail!(
                "Blocked destructive command ({reason} in `{segment}`); pass `allow_destructive: true` if intentional"
            );
        }
    }

    Ok(())
}

fn destructive_argv_reason(argv: &[String]) -> Option<String> {
    if argv.is_empty() {
        return None;
    }
    // Skip leading `sudo`, `env`, or VAR=val wrappers.
    let mut idx = 0;
    while idx < argv.len() {
        let tok = argv[idx].as_str();
        if tok == "sudo" || tok == "command" || tok == "env" || tok.contains('=') {
            idx += 1;
            continue;
        }
        break;
    }
    let slice = argv.get(idx..)?;
    let bin = Path::new(slice.first()?.as_str())
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(slice[0].as_str());
    let args = &slice[1..];

    match bin {
        "rm" => {
            let mut recursive = false;
            let mut force = false;
            let mut targets = Vec::new();
            let mut after_ddash = false;
            for arg in args {
                if !after_ddash && arg == "--" {
                    after_ddash = true;
                    continue;
                }
                if !after_ddash && arg.starts_with("--") {
                    if arg == "--recursive" {
                        recursive = true;
                    } else if arg == "--force" {
                        force = true;
                    }
                    continue;
                }
                if !after_ddash && arg.starts_with('-') && arg.len() > 1 {
                    if arg.contains('r') || arg.contains('R') {
                        recursive = true;
                    }
                    if arg.contains('f') {
                        force = true;
                    }
                    continue;
                }
                targets.push(arg.as_str());
            }
            if recursive {
                for target in targets {
                    let trimmed = target.trim_end_matches('/');
                    if target == "/"
                        || trimmed.is_empty()
                        || target == "/*"
                        || target == "~"
                        || target.starts_with("~/")
                        || target == "$HOME"
                        || target.starts_with("$HOME/")
                        || target == "${HOME}"
                        || target == ".."
                        || target.starts_with("../")
                        || trimmed == ".git"
                        || trimmed.ends_with("/.git")
                    {
                        let mode = if force { "rm -rf" } else { "rm -r" };
                        return Some(format!("{mode} targeting protected path `{target}`"));
                    }
                }
            }
            None
        }
        "git" => {
            let mut sub_idx = 0;
            while sub_idx < args.len() {
                let a = args[sub_idx].as_str();
                if matches!(a, "-C" | "-c" | "--git-dir" | "--work-tree") {
                    sub_idx += 2;
                    continue;
                }
                if a.starts_with('-') {
                    sub_idx += 1;
                    continue;
                }
                break;
            }
            let sub = args.get(sub_idx)?.as_str();
            let rest = &args[sub_idx + 1..];
            match sub {
                "push" => {
                    if rest.iter().any(|a| {
                        a == "-f"
                            || a == "--force"
                            || a == "--force-with-lease"
                            || a.starts_with("--force-with-lease=")
                    }) {
                        return Some("git push --force".to_owned());
                    }
                    None
                }
                "reset" => {
                    if rest.iter().any(|a| a == "--hard") {
                        return Some("git reset --hard".to_owned());
                    }
                    None
                }
                "clean" => {
                    let has_force = rest.iter().any(|a| {
                        a == "--force" || (a.starts_with('-') && !a.starts_with("--") && a.contains('f'))
                    });
                    if has_force {
                        return Some("git clean -f".to_owned());
                    }
                    None
                }
                _ => None,
            }
        }
        "dd" => {
            if args.iter().any(|a| a.starts_with("of=/dev/")) {
                return Some("dd writing directly to /dev/*".to_owned());
            }
            None
        }
        "shutdown" | "reboot" | "halt" | "poweroff" => {
            Some(format!("system power command `{bin}`"))
        }
        other if other.starts_with("mkfs") => Some(format!("filesystem format command `{other}`")),
        _ => None,
    }
}

/// Snapshot `git status --porcelain=v1 -uall` inside `root` (returns `None` outside a Git repo).
pub async fn snapshot_git_status(root: &Path) -> Option<BTreeMap<String, String>> {
    let out = TokioCommand::new("git")
        .arg("-C")
        .arg(root)
        .args(["status", "--porcelain=v1", "-uall"])
        .output()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut map = BTreeMap::new();
    for line in text.lines() {
        if line.len() < 4 {
            continue;
        }
        let status = line[..2].to_owned();
        let path = line[3..].to_owned();
        map.insert(path, status);
    }
    Some(map)
}

/// Compute sorted list of paths whose Git status changed or appeared between snapshots.
pub fn diff_git_status(
    before: &BTreeMap<String, String>,
    after: &BTreeMap<String, String>,
) -> Vec<String> {
    let mut changed = Vec::new();
    for (path, status) in after {
        if before.get(path) != Some(status) {
            changed.push(format!("{} {}", status.trim(), path));
        }
    }
    for path in before.keys() {
        if !after.contains_key(path) {
            changed.push(format!("clean {path}"));
        }
    }
    changed.sort();
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_destructive_commands_and_allows_safe_ones() {
        assert!(check_destructive_command("rm -rf /").is_err());
        assert!(check_destructive_command("rm -rf .git").is_err());
        assert!(check_destructive_command("git push --force origin main").is_err());
        assert!(check_destructive_command("git reset --hard HEAD~1").is_err());
        assert!(check_destructive_command("git clean -fdx").is_err());
        assert!(check_destructive_command("echo ok && rm -rf ~").is_err());
        assert!(check_destructive_command("rm -rf ./tmp-build").is_ok());
        assert!(check_destructive_command("git status --short").is_ok());
        assert!(check_destructive_command("cargo test").is_ok());
    }

    #[tokio::test]
    async fn persistent_shell_preserves_cwd_and_env_and_runs_inprocess_builtins() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let sub = tmp.path().join("sub");
        std::fs::create_dir_all(&sub)?;
        std::fs::write(sub.join("data.json"), r#"{"name":"omp","count":42}"#)?;

        let pool = ShellPool::new();
        let r1 = execute(
            &pool,
            ShellInput {
                action: None,
                root: tmp.path().to_path_buf(),
                command: Some("export MY_TEST_VAR=hello_omp && cd sub && pwd".into()),
                commands: None,
                session_id: Some("s1".into()),
                cwd: None,
                env: None,
                timeout_sec: Some(20),
                minimize: Some(true),
                max_bytes: None,
                allow_destructive: None,
                track_changes: None,
            },
        )
        .await?;
        assert_eq!(r1["exit_code"], 0);
        assert_eq!(r1["moved_cwd"], true);

        let r2 = execute(
            &pool,
            ShellInput {
                action: None,
                root: tmp.path().to_path_buf(),
                command: Some(r#"echo "$MY_TEST_VAR" && jq -r '.name + ":" + (.count|tostring)' data.json"#.into()),
                commands: None,
                session_id: Some("s1".into()),
                cwd: None,
                env: None,
                timeout_sec: Some(20),
                minimize: Some(true),
                max_bytes: None,
                allow_destructive: None,
                track_changes: None,
            },
        )
        .await?;
        assert_eq!(r2["exit_code"], 0);
        let out = r2["output"].as_str().unwrap_or("");
        assert!(out.contains("hello_omp"), "missing persisted env var: {out}");
        assert!(out.contains("omp:42"), "missing in-process jq output: {out}");

        pool.shutdown_all().await;
        Ok(())
    }

    #[tokio::test]
    async fn batch_shell_runs_multiple_commands_concurrently() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let pool = ShellPool::new();
        let res = execute(
            &pool,
            ShellInput {
                action: None,
                root: tmp.path().to_path_buf(),
                command: None,
                commands: Some(vec![
                    BatchShellItem {
                        name: Some("first".into()),
                        command: "echo alpha".into(),
                        cwd: None,
                        timeout_sec: None,
                        max_bytes: None,
                    },
                    BatchShellItem {
                        name: Some("second".into()),
                        command: "echo beta".into(),
                        cwd: None,
                        timeout_sec: None,
                        max_bytes: Some(1000),
                    },
                ]),
                session_id: None,
                cwd: None,
                env: None,
                timeout_sec: Some(20),
                minimize: Some(true),
                max_bytes: Some(2000),
                allow_destructive: None,
                track_changes: None,
            },
        )
        .await?;
        assert_eq!(res["mode"], "batch");
        assert_eq!(res["all_passed"], true);
        assert_eq!(res["count"], 2);
        Ok(())
    }

    #[test]
    fn batch_shell_item_accepts_common_aliases() -> Result<()> {
        let item: BatchShellItem = serde_json::from_value(json!({
            "label": "check",
            "cmd": "echo ok",
            "max_bytes": 4096
        }))?;
        assert_eq!(item.name.as_deref(), Some("check"));
        assert_eq!(item.command, "echo ok");
        assert_eq!(item.max_bytes, Some(4096));
        Ok(())
    }

    #[tokio::test]
    async fn drop_cancels_inflight_shell_run_and_releases_session() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let pool = Arc::new(ShellPool::new());
        let root = tmp.path().to_path_buf();

        let p1 = Arc::clone(&pool);
        let r1 = root.clone();
        let slow = tokio::spawn(async move {
            execute(
                &p1,
                ShellInput {
                    action: None,
                    root: r1,
                    command: Some("sleep 30".into()),
                    commands: None,
                    session_id: Some("cancel_test".into()),
                    cwd: None,
                    env: None,
                    timeout_sec: Some(30),
                    minimize: Some(false),
                    max_bytes: None,
                    allow_destructive: None,
                    track_changes: None,
                },
            )
            .await
        });

        tokio::time::sleep(Duration::from_millis(200)).await;
        slow.abort();
        let _ = slow.await;

        let res = execute(
            &pool,
            ShellInput {
                action: None,
                root,
                command: Some("echo recovered".into()),
                commands: None,
                session_id: Some("cancel_test".into()),
                cwd: None,
                env: None,
                timeout_sec: Some(5),
                minimize: Some(false),
                max_bytes: None,
                allow_destructive: None,
                track_changes: None,
            },
        )
        .await?;
        assert_eq!(res["exit_code"], 0);
        assert!(res["output"].as_str().unwrap_or("").contains("recovered"));
        pool.shutdown_all().await;
        Ok(())
    }

    #[tokio::test]
    async fn busy_default_session_uses_ephemeral_shell() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let pool = Arc::new(ShellPool::new());
        let root = tmp.path().to_path_buf();

        let p1 = Arc::clone(&pool);
        let r1 = root.clone();
        let holder = tokio::spawn(async move {
            execute(
                &p1,
                ShellInput {
                    action: None,
                    root: r1,
                    command: Some("sleep 4".into()),
                    commands: None,
                    session_id: None,
                    cwd: None,
                    env: None,
                    timeout_sec: Some(10),
                    minimize: Some(false),
                    max_bytes: None,
                    allow_destructive: None,
                    track_changes: None,
                },
            )
            .await
        });

        tokio::time::sleep(Duration::from_millis(200)).await;
        let started = Instant::now();
        let res = execute(
            &pool,
            ShellInput {
                action: None,
                root,
                command: Some("echo fast".into()),
                commands: None,
                session_id: None,
                cwd: None,
                env: None,
                timeout_sec: Some(5),
                minimize: Some(false),
                max_bytes: None,
                allow_destructive: None,
                track_changes: None,
            },
        )
        .await?;
        assert!(started.elapsed() < Duration::from_secs(3));
        assert_eq!(res["exit_code"], 0);
        assert_eq!(res["session_id"], "ephemeral");
        assert!(res["output"].as_str().unwrap_or("").contains("fast"));

        holder.abort();
        let _ = holder.await;
        pool.shutdown_all().await;
        Ok(())
    }

    #[tokio::test]
    async fn busy_explicit_session_fails_fast() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let pool = Arc::new(ShellPool::new());
        let root = tmp.path().to_path_buf();

        let p1 = Arc::clone(&pool);
        let r1 = root.clone();
        let holder = tokio::spawn(async move {
            execute(
                &p1,
                ShellInput {
                    action: None,
                    root: r1,
                    command: Some("sleep 8".into()),
                    commands: None,
                    session_id: Some("worker".into()),
                    cwd: None,
                    env: None,
                    timeout_sec: Some(15),
                    minimize: Some(false),
                    max_bytes: None,
                    allow_destructive: None,
                    track_changes: None,
                },
            )
            .await
        });

        tokio::time::sleep(Duration::from_millis(200)).await;
        let err = execute(
            &pool,
            ShellInput {
                action: None,
                root,
                command: Some("echo blocked".into()),
                commands: None,
                session_id: Some("worker".into()),
                cwd: None,
                env: None,
                timeout_sec: Some(10),
                minimize: Some(false),
                max_bytes: None,
                allow_destructive: None,
                track_changes: None,
            },
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("is busy"), "{err}");

        holder.abort();
        let _ = holder.await;
        pool.shutdown_all().await;
        Ok(())
    }

    #[tokio::test]
    async fn persistent_timeout_populates_working_dir_and_helpful_note() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let pool = ShellPool::new();
        let res = execute(
            &pool,
            ShellInput {
                action: None,
                root: tmp.path().to_path_buf(),
                command: Some("sleep 5".into()),
                commands: None,
                session_id: Some("timeout_note".into()),
                cwd: None,
                env: None,
                timeout_sec: Some(1),
                minimize: Some(false),
                max_bytes: None,
                allow_destructive: None,
                track_changes: None,
            },
        )
        .await?;
        assert_eq!(res["timed_out"], true);
        assert!(res["working_dir"].as_str().is_some_and(|s| !s.is_empty()));
        assert!(
            res["note"]
                .as_str()
                .is_some_and(|s| s.contains("timed out after 1s")),
            "unexpected note: {res}"
        );
        pool.shutdown_all().await;
        Ok(())
    }
}
