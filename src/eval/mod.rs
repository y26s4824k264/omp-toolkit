//! Cross-platform persistent Code-Mode `eval` tool (Python & JS/Bun/Node REPL)
//! with in-process `omp.*` loopback bridge for single-turn AST/LSP/Shell orchestration.

pub mod bridge;

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use rmcp::schemars::{self, JsonSchema};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, BufWriter},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::Mutex,
    task::JoinHandle,
    time::timeout,
};

use crate::{
    eval::bridge::EvalBridge,
    lsp::pool::LspPool,
    output_budget::{DEFAULT_INLINE_MAX_BYTES, truncate_or_spill},
    path_guard::resolve_root,
    read_ledger::ReadLedger,
    shell::{ShellPool, diff_git_status, snapshot_git_status},
};
use omp_edit::store::EditStore;

const WORKER_PY: &str = include_str!("worker_py.py");
const WORKER_JS: &str = include_str!("worker_js.mjs");

const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(20 * 60);
const RSS_WARNING_MB: f64 = 2048.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EvalLang {
    Python,
    JavaScript,
}

impl EvalLang {
    fn parse(raw: Option<&str>) -> Result<Self> {
        match raw.unwrap_or("py").trim().to_ascii_lowercase().as_str() {
            "py" | "python" | "python3" => Ok(Self::Python),
            "js" | "javascript" | "node" | "bun" => Ok(Self::JavaScript),
            other => bail!("unsupported eval lang '{other}'; expected 'py' or 'js'"),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Python => "py",
            Self::JavaScript => "js",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct EvalKey {
    root: PathBuf,
    lang: EvalLang,
    session_id: String,
}

#[derive(Debug, Deserialize)]
struct WorkerReply {
    ok: bool,
    #[serde(default)]
    stdout: String,
    #[serde(default)]
    stderr: String,
    #[serde(default)]
    value: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    rss_mb: f64,
}

struct WorkerProcess {
    runtime: String,
    child: Child,
    stdin: BufWriter<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    last_used: Instant,
    idle_timeout: Duration,
}

impl WorkerProcess {
    async fn spawn(lang: EvalLang, root: &Path, bridge: &EvalBridge) -> Result<Self> {
        let (runtime, mut cmd) = build_worker_command(lang)?;
        cmd.current_dir(root)
            .env("OMP_BRIDGE_ADDR", bridge.addr_string())
            .env("OMP_BRIDGE_TOKEN", bridge.token())
            .env("OMP_ROOT", root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        let mut child = cmd
            .spawn()
            .with_context(|| format!("spawn {} eval kernel ({runtime})", lang.as_str()))?;
        let stdin = BufWriter::new(child.stdin.take().context("capture eval stdin")?);
        let mut stdout = BufReader::new(child.stdout.take().context("capture eval stdout")?);

        let mut ready_line = String::new();
        let n = timeout(Duration::from_secs(15), stdout.read_line(&mut ready_line))
            .await
            .context("timed out waiting for eval kernel startup")??;
        if n == 0 {
            bail!("{} eval kernel ({runtime}) exited during startup", lang.as_str());
        }
        let parsed: Value = serde_json::from_str(ready_line.trim()).with_context(|| {
            format!(
                "invalid startup banner from {} eval kernel: {}",
                lang.as_str(),
                ready_line.trim()
            )
        })?;
        if parsed.get("ready") != Some(&Value::Bool(true)) {
            bail!("eval kernel did not signal ready: {parsed}");
        }

        Ok(Self {
            runtime,
            child,
            stdin,
            stdout,
            last_used: Instant::now(),
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
        })
    }

    async fn run_cell(&mut self, code: &str, cell_timeout: Duration) -> Result<WorkerReply> {
        let req = json!({ "code": code });
        let mut wire = serde_json::to_string(&req)?;
        wire.push('\n');
        self.stdin.write_all(wire.as_bytes()).await?;
        self.stdin.flush().await?;

        let mut line = String::new();
        let n = timeout(cell_timeout, self.stdout.read_line(&mut line))
            .await
            .map_err(|_| anyhow::anyhow!("eval cell timed out after {}s", cell_timeout.as_secs()))??;
        if n == 0 {
            bail!("eval kernel ({}) terminated unexpectedly", self.runtime);
        }
        self.last_used = Instant::now();
        serde_json::from_str(line.trim()).context("parse eval worker response")
    }

    async fn kill(&mut self) {
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
    }
}

fn build_worker_command(lang: EvalLang) -> Result<(String, Command)> {
    match lang {
        EvalLang::Python => {
            #[cfg(windows)]
            let candidates: &[(&str, &[&str])] = &[
                ("python", &["-u", "-c"]),
                ("py", &["-3", "-u", "-c"]),
                ("python3", &["-u", "-c"]),
            ];
            #[cfg(not(windows))]
            let candidates: &[(&str, &[&str])] = &[
                ("python3", &["-u", "-c"]),
                ("python", &["-u", "-c"]),
            ];
            for (bin, prefix) in candidates {
                if let Some(found) = crate::lsp::config::resolve_command(bin) {
                    let mut cmd = Command::new(&found);
                    cmd.args(*prefix).arg(WORKER_PY);
                    return Ok((bin.to_string(), cmd));
                }
            }
            bail!("no Python interpreter found on PATH (tried python3 / python)");
        }
        EvalLang::JavaScript => {
            for (bin, flag) in [("bun", "-e"), ("node", "--input-type=module")] {
                if let Some(found) = crate::lsp::config::resolve_command(bin) {
                    let mut cmd = Command::new(&found);
                    if bin == "bun" {
                        cmd.arg(flag).arg(WORKER_JS);
                    } else {
                        cmd.arg(flag).arg("-e").arg(WORKER_JS);
                    }
                    return Ok((bin.to_string(), cmd));
                }
            }
            bail!("no JavaScript runtime found on PATH (tried bun / node)");
        }
    }
}

pub struct EvalPool {
    lsp_pool: Arc<LspPool>,
    shell_pool: Arc<ShellPool>,
    read_ledger: Arc<ReadLedger>,
    edit_store: Arc<EditStore>,
    bridge: Mutex<Option<Arc<EvalBridge>>>,
    workers: Mutex<HashMap<EvalKey, Arc<Mutex<WorkerProcess>>>>,
}

impl EvalPool {
    pub fn new(lsp_pool: Arc<LspPool>, shell_pool: Arc<ShellPool>) -> Self {
        Self::new_with_state(
            lsp_pool,
            shell_pool,
            Arc::new(ReadLedger::new()),
            Arc::new(EditStore::new()),
        )
    }

    pub fn new_with_state(
        lsp_pool: Arc<LspPool>,
        shell_pool: Arc<ShellPool>,
        read_ledger: Arc<ReadLedger>,
        edit_store: Arc<EditStore>,
    ) -> Self {
        Self {
            lsp_pool,
            shell_pool,
            read_ledger,
            edit_store,
            bridge: Mutex::new(None),
            workers: Mutex::new(HashMap::new()),
        }
    }

    async fn ensure_bridge(&self) -> Result<Arc<EvalBridge>> {
        let mut guard = self.bridge.lock().await;
        if let Some(ref b) = *guard {
            return Ok(Arc::clone(b));
        }
        let started = Arc::new(
            EvalBridge::start(
                Arc::clone(&self.lsp_pool),
                Arc::clone(&self.shell_pool),
                Arc::clone(&self.read_ledger),
                Arc::clone(&self.edit_store),
            )
            .await?,
        );
        *guard = Some(Arc::clone(&started));
        Ok(started)
    }

    async fn get_or_spawn(
        &self,
        key: &EvalKey,
        bridge: &EvalBridge,
    ) -> Result<Arc<Mutex<WorkerProcess>>> {
        if let Some(existing) = self.workers.lock().await.get(key).cloned() {
            return Ok(existing);
        }
        let worker = Arc::new(Mutex::new(
            WorkerProcess::spawn(key.lang, &key.root, bridge).await?,
        ));
        let mut guard = self.workers.lock().await;
        if let Some(existing) = guard.get(key).cloned() {
            drop(guard);
            worker.lock().await.kill().await;
            return Ok(existing);
        }
        guard.insert(key.clone(), Arc::clone(&worker));
        Ok(worker)
    }

    async fn remove_and_kill(&self, key: &EvalKey) -> bool {
        let removed = self.workers.lock().await.remove(key);
        if let Some(worker) = removed {
            worker.lock().await.kill().await;
            true
        } else {
            false
        }
    }

    pub async fn list_sessions(&self) -> Vec<Value> {
        let entries: Vec<(EvalKey, Arc<Mutex<WorkerProcess>>)> = {
            let guard = self.workers.lock().await;
            guard
                .iter()
                .map(|(k, v)| (k.clone(), Arc::clone(v)))
                .collect()
        };
        let now = Instant::now();
        let mut out = Vec::with_capacity(entries.len());
        for (k, w) in entries {
            if let Ok(guard) = w.try_lock() {
                out.push(json!({
                    "session_id": k.session_id,
                    "lang": k.lang.as_str(),
                    "runtime": guard.runtime,
                    "root": k.root,
                    "idle_secs": now.saturating_duration_since(guard.last_used).as_secs(),
                }));
            } else {
                out.push(json!({
                    "session_id": k.session_id,
                    "lang": k.lang.as_str(),
                    "root": k.root,
                    "busy": true,
                }));
            }
        }
        out
    }

    pub async fn reap_idle(&self) -> usize {
        let candidates: Vec<(EvalKey, Arc<Mutex<WorkerProcess>>)> = {
            let guard = self.workers.lock().await;
            guard
                .iter()
                .map(|(k, v)| (k.clone(), Arc::clone(v)))
                .collect()
        };
        let now = Instant::now();
        let mut expired = Vec::new();
        for (k, w) in candidates {
            if let Ok(guard) = w.try_lock()
                && now.saturating_duration_since(guard.last_used) >= guard.idle_timeout
            {
                expired.push(k);
            }
        }
        let mut count = 0;
        for key in expired {
            if self.remove_and_kill(&key).await {
                count += 1;
            }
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
        let workers: Vec<Arc<Mutex<WorkerProcess>>> = {
            let mut guard = self.workers.lock().await;
            guard.drain().map(|(_, v)| v).collect()
        };
        futures::future::join_all(workers.into_iter().map(|worker| async move {
            worker.lock().await.kill().await;
        }))
        .await;
        *self.bridge.lock().await = None;
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct EvalInput {
    /// Action: `run` (default), `sessions`, `reset`, or `close`.
    pub action: Option<String>,
    /// Absolute project root directory.
    pub root: PathBuf,
    /// Kernel language: `py` (default, Python 3) or `js` (Bun or Node.js >= 20).
    pub lang: Option<String>,
    /// Code cell to execute in the persistent kernel. Variables survive across calls.
    /// Exposes `ROOT` and `omp` (`outline`, `summary`, `ast_grep`, `ast_edit`, `batch_edit`, `lsp`, `shell`, `read`, `minimize`, `git_conflicts`).
    pub code: Option<String>,
    /// Persistent kernel session ID (default: `"default"`).
    pub session_id: Option<String>,
    /// Per-cell timeout in seconds (default: 30, clamped 1..=300). Timed-out kernels are killed and reset cleanly.
    pub timeout_sec: Option<u64>,
    /// Maximum inline UTF-8 bytes before spilling full output to disk (default: 8500, clamped 500..=32000).
    pub max_bytes: Option<usize>,
    /// When true inside a Git repo, report `changed_files` detected before vs. after cell execution (default: false).
    pub track_changes: Option<bool>,
}

/// Execute a persistent Python or JS Code-Mode cell.
pub async fn execute(pool: &EvalPool, input: EvalInput) -> Result<Value> {
    let root = resolve_root(&input.root)?;
    let action = input
        .action
        .as_deref()
        .unwrap_or("run")
        .trim()
        .to_ascii_lowercase();
    let lang = EvalLang::parse(input.lang.as_deref())?;
    let session_id = input
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("default")
        .to_owned();
    let key = EvalKey {
        root: root.clone(),
        lang,
        session_id: session_id.clone(),
    };

    match action.as_str() {
        "sessions" => {
            return Ok(json!({ "sessions": pool.list_sessions().await }));
        }
        "reset" => {
            let existed = pool.remove_and_kill(&key).await;
            return Ok(json!({
                "status": "reset",
                "lang": lang.as_str(),
                "session_id": session_id,
                "existed": existed,
            }));
        }
        "close" => {
            let existed = pool.remove_and_kill(&key).await;
            return Ok(json!({
                "status": "closed",
                "lang": lang.as_str(),
                "session_id": session_id,
                "existed": existed,
            }));
        }
        "run" => {}
        other => bail!("unsupported eval action '{other}'; expected run, sessions, reset, or close"),
    }

    let code = input
        .code
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .context("eval `run` requires non-empty `code`")?
        .to_owned();
    let cell_timeout = Duration::from_secs(input.timeout_sec.unwrap_or(30).clamp(1, 300));
    let max_bytes = input
        .max_bytes
        .unwrap_or(DEFAULT_INLINE_MAX_BYTES)
        .clamp(500, 32_000);
    let track_changes = input.track_changes.unwrap_or(false);

    let before_git = if track_changes {
        snapshot_git_status(&root).await
    } else {
        None
    };

    let bridge = pool.ensure_bridge().await?;
    let worker = pool.get_or_spawn(&key, &bridge).await?;
    let started = Instant::now();

    let (runtime, reply_res) = {
        let mut guard = worker.lock().await;
        let rt = guard.runtime.clone();
        let res = guard.run_cell(&code, cell_timeout).await;
        (rt, res)
    };
    let duration_ms = started.elapsed().as_millis() as u64;

    let reply = match reply_res {
        Ok(r) => r,
        Err(err) => {
            // Kill and evict timed-out or crashed kernel so next call starts fresh.
            pool.remove_and_kill(&key).await;
            return Err(err);
        }
    };

    let mut combined = String::new();
    if !reply.stdout.is_empty() {
        combined.push_str(&reply.stdout);
    }
    if !reply.stderr.is_empty() {
        if !combined.is_empty() && !combined.ends_with('\n') {
            combined.push('\n');
        }
        combined.push_str("[stderr]\n");
        combined.push_str(&reply.stderr);
    }
    if let Some(ref val) = reply.value {
        if !combined.is_empty() && !combined.ends_with('\n') {
            combined.push('\n');
        }
        combined.push_str("=> ");
        combined.push_str(val);
    }
    if let Some(ref err) = reply.error {
        if !combined.is_empty() && !combined.ends_with('\n') {
            combined.push('\n');
        }
        combined.push_str("[error]\n");
        combined.push_str(err);
    }

    let budgeted = truncate_or_spill(
        &combined,
        max_bytes,
        &format!("eval-{}-{session_id}", lang.as_str()),
    );
    let changed_files = if let Some(before) = before_git {
        snapshot_git_status(&root)
            .await
            .map(|after| diff_git_status(&before, &after))
    } else {
        None
    };

    let mut payload = json!({
        "ok": reply.ok,
        "lang": lang.as_str(),
        "runtime": runtime,
        "session_id": session_id,
        "duration_ms": duration_ms,
        "rss_mb": reply.rss_mb,
        "truncated": budgeted.truncated,
        "output_bytes": budgeted.text.len(),
        "output": budgeted.text,
    });
    if let Some(spill) = budgeted.spill_path {
        payload["spill_path"] = json!(spill);
    }
    if let Some(changed) = changed_files {
        payload["changed_files"] = json!(changed);
    }
    if reply.rss_mb > RSS_WARNING_MB {
        payload["memory_warning"] = json!(format!(
            "Kernel RSS is {:.1} MB (> {:.0} MB). Consider calling eval with action='reset' when done.",
            reply.rss_mb, RSS_WARNING_MB
        ));
    }
    Ok(payload)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn python_eval_persists_state_and_calls_omp_bridge() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        std::fs::write(
            tmp.path().join("sample.rs"),
            "pub fn greet(name: &str) -> String {\n    format!(\"hi {name}\")\n}\n",
        )?;

        let lsp = Arc::new(LspPool::new());
        let shell = Arc::new(ShellPool::new());
        let pool = EvalPool::new(lsp, shell);

        let r1 = execute(
            &pool,
            EvalInput {
                action: None,
                root: tmp.path().to_path_buf(),
                lang: Some("py".into()),
                code: Some("x = 40\nout = omp.outline('sample.rs')\nprint('syms:', len(out['items']))\nout['items'][0]['name']".into()),
                session_id: Some("py1".into()),
                timeout_sec: Some(20),
                max_bytes: None,
                track_changes: None,
            },
        )
        .await?;
        assert_eq!(r1["ok"], true, "{r1}");
        let out1 = r1["output"].as_str().unwrap_or("");
        assert!(out1.contains("syms: 1"), "{out1}");
        assert!(out1.contains("greet"), "{out1}");

        let r2 = execute(
            &pool,
            EvalInput {
                action: None,
                root: tmp.path().to_path_buf(),
                lang: Some("py".into()),
                code: Some("sh = omp.shell('echo bridge_ok')\n(x + 2, sh['output'].strip())".into()),
                session_id: Some("py1".into()),
                timeout_sec: Some(20),
                max_bytes: None,
                track_changes: None,
            },
        )
        .await?;
        assert_eq!(r2["ok"], true, "{r2}");
        let out2 = r2["output"].as_str().unwrap_or("");
        assert!(out2.contains("42"), "{out2}");
        assert!(out2.contains("bridge_ok"), "{out2}");

        pool.shutdown_all().await;
        Ok(())
    }

    #[tokio::test]
    async fn js_eval_persists_state_and_calls_omp_bridge() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        std::fs::write(
            tmp.path().join("demo.ts"),
            "export function add(a: number, b: number) { return a + b; }\n",
        )?;

        let lsp = Arc::new(LspPool::new());
        let shell = Arc::new(ShellPool::new());
        let pool = EvalPool::new(lsp, shell);

        let r1 = execute(
            &pool,
            EvalInput {
                action: None,
                root: tmp.path().to_path_buf(),
                lang: Some("js".into()),
                code: Some("const out = await omp.outline('demo.ts'); console.log('count', out.items.length); out.items[0].name".into()),
                session_id: Some("js1".into()),
                timeout_sec: Some(20),
                max_bytes: None,
                track_changes: None,
            },
        )
        .await?;
        assert_eq!(r1["ok"], true, "{r1}");
        let out1 = r1["output"].as_str().unwrap_or("");
        assert!(out1.contains("count 1"), "{out1}");
        assert!(out1.contains("=> add"), "expected trailing expression return: {out1}");

        let r2 = execute(
            &pool,
            EvalInput {
                action: None,
                root: tmp.path().to_path_buf(),
                lang: Some("js".into()),
                code: Some("const sh = await omp.shell('echo js_bridge_ok'); console.log(out.items[0].name, sh.output.trim());".into()),
                session_id: Some("js1".into()),
                timeout_sec: Some(20),
                max_bytes: None,
                track_changes: None,
            },
        )
        .await?;
        assert_eq!(r2["ok"], true, "{r2}");
        let out2 = r2["output"].as_str().unwrap_or("");
        assert!(out2.contains("add js_bridge_ok"), "{out2}");

        // Verify destructuring persistence and block-scoped `for (let i = ...)` NOT leaking globalThis.i
        let r3 = execute(
            &pool,
            EvalInput {
                action: None,
                root: tmp.path().to_path_buf(),
                lang: Some("js".into()),
                code: Some("const { count, items: syms } = await omp.outline('demo.ts'); let sum = 0; for (let i = 0; i < 3; i++) { sum += i; } sum".into()),
                session_id: Some("js1".into()),
                timeout_sec: Some(20),
                max_bytes: None,
                track_changes: None,
            },
        )
        .await?;
        assert_eq!(r3["ok"], true, "{r3}");
        assert!(r3["output"].as_str().unwrap_or("").contains("=> 3"), "{r3}");

        let r4 = execute(
            &pool,
            EvalInput {
                action: None,
                root: tmp.path().to_path_buf(),
                lang: Some("js".into()),
                code: Some("({ count, name: syms[0].name, leakedI: typeof globalThis.i })".into()),
                session_id: Some("js1".into()),
                timeout_sec: Some(20),
                max_bytes: None,
                track_changes: None,
            },
        )
        .await?;
        assert_eq!(r4["ok"], true, "{r4}");
        let out4 = r4["output"].as_str().unwrap_or("");
        assert!(out4.contains("count: 1"), "{out4}");
        assert!(out4.contains("add"), "{out4}");
        assert!(out4.contains("undefined"), "loop variable leaked to globalThis: {out4}");

        pool.shutdown_all().await;
        Ok(())
    }

    #[tokio::test]
    async fn eval_bridge_exposes_batch_edit_and_git_conflicts() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        std::fs::write(
            tmp.path().join("conflict.txt"),
            "<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> feat\n",
        )?;
        let lsp = Arc::new(LspPool::new());
        let shell = Arc::new(ShellPool::new());
        let pool = EvalPool::new(lsp, shell);

        let py_res = execute(
            &pool,
            EvalInput {
                action: None,
                root: tmp.path().to_path_buf(),
                lang: Some("py".into()),
                code: Some(
                    "c = omp.git_conflicts('scan')\ne = omp.batch_edit([{'path': 'note.txt', 'create': 'from_py\\n'}])\n(c['total_conflicts'], e['files_changed'])"
                        .into(),
                ),
                session_id: Some("bridge_py".into()),
                timeout_sec: Some(20),
                max_bytes: None,
                track_changes: None,
            },
        )
        .await?;
        assert_eq!(py_res["ok"], true, "{py_res}");
        assert!(py_res["output"].as_str().unwrap_or("").contains("(1, 1)"), "{py_res}");
        assert_eq!(std::fs::read_to_string(tmp.path().join("note.txt"))?, "from_py\n");

        let js_res = execute(
            &pool,
            EvalInput {
                action: None,
                root: tmp.path().to_path_buf(),
                lang: Some("js".into()),
                code: Some(
                    "const c = await omp.git_conflicts('scan'); const e = await omp.batch_edit([{ path: 'note.txt', hunks: [{ target: 'from_py', replacement: 'from_js' }] }]); `${c.total_conflicts}:${e.files_changed}`"
                        .into(),
                ),
                session_id: Some("bridge_js".into()),
                timeout_sec: Some(20),
                max_bytes: None,
                track_changes: None,
            },
        )
        .await?;
        assert_eq!(js_res["ok"], true, "{js_res}");
        assert!(js_res["output"].as_str().unwrap_or("").contains("=> 1:1"), "{js_res}");
        assert_eq!(std::fs::read_to_string(tmp.path().join("note.txt"))?, "from_js\n");

        pool.shutdown_all().await;
        Ok(())
    }

    #[tokio::test]
    async fn eval_timeout_kills_and_recovers_kernel() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let lsp = Arc::new(LspPool::new());
        let shell = Arc::new(ShellPool::new());
        let pool = EvalPool::new(lsp, shell);

        let err = execute(
            &pool,
            EvalInput {
                action: None,
                root: tmp.path().to_path_buf(),
                lang: Some("py".into()),
                code: Some("import time; time.sleep(5)".into()),
                session_id: Some("hang".into()),
                timeout_sec: Some(1),
                max_bytes: None,
                track_changes: None,
            },
        )
        .await;
        assert!(err.is_err());

        // Subsequent cell on same session_id should spawn a clean fresh kernel.
        let ok = execute(
            &pool,
            EvalInput {
                action: None,
                root: tmp.path().to_path_buf(),
                lang: Some("py".into()),
                code: Some("1 + 1".into()),
                session_id: Some("hang".into()),
                timeout_sec: Some(10),
                max_bytes: None,
                track_changes: None,
            },
        )
        .await?;
        assert_eq!(ok["ok"], true);
        assert!(ok["output"].as_str().unwrap_or("").contains("2"));
        pool.shutdown_all().await;
        Ok(())
    }
}
