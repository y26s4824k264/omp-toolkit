//! In-process stdio MCP server exposing 14 high-signal OMP tools:
//! `repo_index`, `smart_read`, `code_summary`, `code_outline`, `ast_grep`, `ast_edit`,
//! `batch_edit`, `lsp`, `shell`, `eval`, `memory`, `debug`,
//! `minimize_output`, and `git_conflicts`.

use std::{sync::Arc, time::Duration};

use anyhow::Result;
use omp_edit::store::EditStore;
use rmcp::{
    ServerHandler, ServiceExt,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig},
    tool, tool_handler, tool_router,
    transport::stdio,
};
use serde_json::Value;

use crate::{
    batch_edit::{self, BatchEditInput},
    code_ast::{self, AstEditInput, AstGrepInput, OutlineInput, SummaryInput},
    conflicts::{self, ConflictsInput},
    dap::{self, DebugInput, session::DapManager},
    eval::{self, EvalInput, EvalPool},
    lsp::{self, LspInput, pool::LspPool},
    memory::{self, MemoryInput},
    minimize::{self, MinimizeInput},
    output_budget::{DEFAULT_INLINE_MAX_BYTES, budget_json_response, budget_text_response},
    read_ledger::ReadLedger,
    repo_index::{self, RepoIndexInput},
    shell::{self, ShellInput, ShellPool},
    smart_read::{self, SmartReadInput},
};

#[derive(Clone)]
pub struct OmpMcpServer {
    lsp_pool: Arc<LspPool>,
    dap_manager: Arc<DapManager>,
    shell_pool: Arc<ShellPool>,
    eval_pool: Arc<EvalPool>,
    read_ledger: Arc<ReadLedger>,
    edit_store: Arc<EditStore>,
    tool_router: ToolRouter<Self>,
}

impl Default for OmpMcpServer {
    fn default() -> Self {
        Self::new()
    }
}

impl OmpMcpServer {
    pub fn new() -> Self {
        let lsp_pool = Arc::new(LspPool::new());
        let shell_pool = Arc::new(ShellPool::new());
        let read_ledger = Arc::new(ReadLedger::new());
        let edit_store = Arc::new(EditStore::new());
        let eval_pool = Arc::new(EvalPool::new_with_state(
            Arc::clone(&lsp_pool),
            Arc::clone(&shell_pool),
            Arc::clone(&read_ledger),
            Arc::clone(&edit_store),
        ));
        Self {
            lsp_pool,
            dap_manager: Arc::new(DapManager::new()),
            shell_pool,
            eval_pool,
            read_ledger,
            edit_store,
            tool_router: Self::tool_router(),
        }
    }

    pub async fn shutdown(&self) {
        tokio::join!(
            self.eval_pool.shutdown_all(),
            self.shell_pool.shutdown_all(),
            self.lsp_pool.shutdown_all(),
            self.dap_manager.shutdown_all(),
        );
    }
}

#[tool_router]
impl OmpMcpServer {
    #[tool(
        description = "Zero-embedding incremental Tree-sitter repo index (AST-chunk BM25F + CJK + PageRank). Actions: `search` (RRF fused), `map`, `symbols`, `rank`, `references`, `refresh`, `status`, `clear`.",
        annotations(read_only_hint = true)
    )]
    async fn repo_index(&self, Parameters(input): Parameters<RepoIndexInput>) -> CallToolResult {
        let budget = input
            .max_bytes
            .unwrap_or(DEFAULT_INLINE_MAX_BYTES)
            .clamp(1_000, DEFAULT_INLINE_MAX_BYTES);
        let res = repo_index::execute_async(input, Some(&self.lsp_pool)).await;
        json_result_budgeted("repo_index", budget, res)
    }

    #[tool(
        description = "Multi-source reader with ReadLedger dedup/delta-diff and `[path#TAG]` hashline snapshots: line selectors (`1-40,-20`), `jaq` JSON/JSONL, read-only SQLite, `.zip`/`.tar.gz`, PDF->Markdown, `.ipynb`, and `ledger_action`.",
        annotations(read_only_hint = true)
    )]
    async fn smart_read(&self, Parameters(input): Parameters<SmartReadInput>) -> CallToolResult {
        if let Some(ref file) = input.file {
            lsp::spawn_prewarm_for_file(
                Arc::clone(&self.lsp_pool),
                input.root.clone(),
                file.clone(),
            );
        }
        let ledger = Arc::clone(&self.read_ledger);
        let store = Arc::clone(&self.edit_store);
        let res = tokio::task::spawn_blocking(move || {
            smart_read::execute(input, Some(&ledger), Some(&store))
        })
        .await
        .map_err(anyhow::Error::from)
        .and_then(|inner| inner);
        text_result_budgeted("smart_read", DEFAULT_INLINE_MAX_BYTES, res)
    }

    #[tool(
        description = "Tree-sitter AST-folded file summary (`unfold_until_lines`) or full syntactic block expansion (`block_line`). Wired to session ReadLedger (`force: true` to bypass) and optional `hashline: true` tagging.",
        annotations(read_only_hint = true)
    )]
    async fn code_summary(&self, Parameters(input): Parameters<SummaryInput>) -> CallToolResult {
        lsp::spawn_prewarm_for_file(
            Arc::clone(&self.lsp_pool),
            input.root.clone(),
            input.file.clone(),
        );
        let ledger = Arc::clone(&self.read_ledger);
        let store = Arc::clone(&self.edit_store);
        let res = tokio::task::spawn_blocking(move || {
            code_ast::code_summary_with_state(input, Some(&ledger), Some(&store))
        })
        .await
        .map_err(anyhow::Error::from)
        .and_then(|inner| inner);
        text_result_budgeted("code_summary", DEFAULT_INLINE_MAX_BYTES, res)
    }

    #[tool(
        description = "List top-level symbols (functions, structs, classes, interfaces, methods) and their line ranges in a source file using tree-sitter — instant, zero LSP startup overhead, wired to session ReadLedger (`force: true` to bypass dedup).",
        annotations(read_only_hint = true)
    )]
    async fn code_outline(&self, Parameters(input): Parameters<OutlineInput>) -> CallToolResult {
        let ledger = Arc::clone(&self.read_ledger);
        let res = tokio::task::spawn_blocking(move || {
            code_ast::code_outline_with_state(input, Some(&ledger))
        })
        .await
        .map_err(anyhow::Error::from)
        .and_then(|inner| inner);
        json_result_budgeted("code_outline", DEFAULT_INLINE_MAX_BYTES, res)
    }

    #[tool(
        description = "Parallel repo-wide AST structural search via tree-sitter & ast-grep with metavariables, glob scoping, and pagination.",
        annotations(read_only_hint = true)
    )]
    async fn ast_grep(&self, Parameters(input): Parameters<AstGrepInput>) -> CallToolResult {
        json_result_budgeted("ast_grep", DEFAULT_INLINE_MAX_BYTES, code_ast::ast_grep(input).await)
    }

    #[tool(
        description = "Full-repository parallel AST structural rewrite with post-rewrite tree-sitter syntax validation. Defaults to `apply: false` (returns unified diff preview without modifying disk); set `apply: true` to write atomically."
    )]
    async fn ast_edit(&self, Parameters(input): Parameters<AstEditInput>) -> CallToolResult {
        json_result_budgeted(
            "ast_edit",
            DEFAULT_INLINE_MAX_BYTES,
            code_ast::ast_edit_with_state(input, Some(&self.read_ledger), Some(&self.lsp_pool))
                .await,
        )
    }

    #[tool(
        description = "Atomic multi-file/multi-hunk editor (`mode`: `hunks` default, or `hashline`/`apply_patch`/`patch`/`replace`/`sloppy` via `payload`) with auto-generated file guard, `.ipynb`, unified `diff`, and inline `verify`."
    )]
    async fn batch_edit(&self, Parameters(input): Parameters<BatchEditInput>) -> CallToolResult {
        json_result_budgeted(
            "batch_edit",
            DEFAULT_INLINE_MAX_BYTES,
            batch_edit::execute_with_full_state(
                &self.shell_pool,
                input,
                Some(&self.read_ledger),
                Some(&self.edit_store),
                Some(&self.lsp_pool),
            )
            .await,
        )
    }

    #[tool(
        description = "Persistent LSP intelligence: `status`, `diagnostics`, `definition`, `references`, `hover`, `type_definition`, `implementation`, `symbols`, `workspace_symbols`, `code_actions`, `rename`, `rename_file`, `reload`, `shutdown`."
    )]
    async fn lsp(&self, Parameters(input): Parameters<LspInput>) -> CallToolResult {
        json_result_budgeted("lsp", DEFAULT_INLINE_MAX_BYTES, lsp::execute(&self.lsp_pool, input).await)
    }

    #[tool(
        description = "Embedded Bash 5.3 shell with persistent sessions, in-process coreutils (rg/fd/jq/sed/awk/git), concurrent batch `commands`, auto-minimizer, AST safety guard, and Git change tracking."
    )]
    async fn shell(&self, Parameters(input): Parameters<ShellInput>) -> CallToolResult {
        let budget = input
            .max_bytes
            .unwrap_or(DEFAULT_INLINE_MAX_BYTES)
            .clamp(500, 32_000);
        json_result_budgeted("shell", budget, shell::execute(&self.shell_pool, input).await)
    }

    #[tool(
        description = "Persistent Code-Mode REPL (`lang`: `py` for Python 3 or `js` for Bun/Node) whose variables survive across turns. Exposes `ROOT` and `omp` (`repo_index`, `smart_read`, `memory`, `outline`, `summary`, `ast_grep`, `ast_edit`, `batch_edit`, `lsp`, `shell`, `read`, `minimize`, `git_conflicts`) for single-turn multi-step code analysis, data processing, and verification with <=8.5 KB inline output budgeting."
    )]
    async fn eval(&self, Parameters(input): Parameters<EvalInput>) -> CallToolResult {
        let budget = input
            .max_bytes
            .unwrap_or(DEFAULT_INLINE_MAX_BYTES)
            .clamp(500, 32_000);
        json_result_budgeted("eval", budget, eval::execute(&self.eval_pool, input).await)
    }

    #[tool(
        description = "Cross-session SQLite FTS5 memory with blake3 file staleness (`stale_files`). Actions: `retain`, `recall`, `list`, `edit`, `forget`, `stats`."
    )]
    async fn memory(&self, Parameters(input): Parameters<MemoryInput>) -> CallToolResult {
        let res = tokio::task::spawn_blocking(move || memory::execute(input))
            .await
            .map_err(anyhow::Error::from)
            .and_then(|inner| inner);
        json_result_budgeted("memory", DEFAULT_INLINE_MAX_BYTES, res)
    }

    #[tool(
        description = "Persistent multi-session DAP debugger supporting 14 adapters (lldb-dap, gdb, codelldb, debugpy, dlv, js-debug-adapter, etc.). Actions: `adapters`, `sessions`, `launch`, `attach`, `set_breakpoint`, `remove_breakpoint`, `continue`, `pause`, `step_over`, `step_in`, `step_out`, `threads`, `stack_trace`, `scopes`, `variables`, `evaluate`, `output`, `terminate`."
    )]
    async fn debug(&self, Parameters(input): Parameters<DebugInput>) -> CallToolResult {
        json_result_budgeted("debug", DEFAULT_INLINE_MAX_BYTES, dap::execute(&self.dap_manager, input).await)
    }

    #[tool(
        description = "Compress verbose CLI output (cargo, git, pytest, jest, tsc, go, docker, gradle, etc.) using OMP's command-aware filters while preserving failure details and summaries.",
        annotations(read_only_hint = true)
    )]
    async fn minimize_output(&self, Parameters(input): Parameters<MinimizeInput>) -> CallToolResult {
        let res = tokio::task::spawn_blocking(move || minimize::minimize_output(input))
            .await
            .map_err(anyhow::Error::from)
            .and_then(|inner| inner);
        json_result_budgeted("minimize_output", DEFAULT_INLINE_MAX_BYTES, res)
    }

    #[tool(
        description = "Scan a file or the entire repository for unresolved Git merge conflict markers (2-way and diff3 3-way) and resolve them structurally (`ours`, `theirs`, `base`, `both`, `both_reverse`, `delete`, or `custom` with `@ours`/`@theirs`/`@base`/`@both` tokens). Defaults to `apply: false` (unified diff preview); set `apply: true` to write atomically."
    )]
    async fn git_conflicts(&self, Parameters(input): Parameters<ConflictsInput>) -> CallToolResult {
        json_result_budgeted(
            "git_conflicts",
            DEFAULT_INLINE_MAX_BYTES,
            conflicts::execute_with_ledger(input, Some(&self.read_ledger)).await,
        )
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for OmpMcpServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("omp-toolkit", env!("CARGO_PKG_VERSION")))
            .with_instructions(
                "Full-power Oh My Pi MCP server (14 tools, universal <=8.5 KB inline spill budgeting): start large-repo exploration with `repo_index` (`map`, `symbols`, `rank`, `references`), use `smart_read` (selectors/JSON/SQLite/archives/PDF/notebooks + `[path#TAG]` hashline) and `code_summary`/`code_outline` (all wired to session ReadLedger to prevent repeat reads), `ast_grep`/`ast_edit` for structural search & refactors, `batch_edit` (`hunks` or `omp-edit` `hashline`/`apply_patch` + auto-generated guard + inline `verify`), `lsp` for IDE semantics, `shell` for persistent/batch Bash 5.3 with auto-minimizer, `eval` for persistent Python/JS Code Mode with `omp.*` helpers, `memory` for cross-session project notes with `blake3` staleness checks, `debug` for live DAP debugging, `minimize_output`, and `git_conflicts`.",
            )
    }
}

/// Serve the MCP server over stdio until EOF or shutdown signal, then cleanly stop
/// all warm LSP/DAP/Shell/Eval processes and exit with status 0.
pub async fn serve_stdio() -> Result<()> {
    let server = OmpMcpServer::new();
    let cleanup = server.clone();
    let lsp_reaper = server.lsp_pool.spawn_idle_reaper(Duration::from_secs(60));
    let shell_reaper = server.shell_pool.spawn_idle_reaper(Duration::from_secs(60));
    let eval_reaper = server.eval_pool.spawn_idle_reaper(Duration::from_secs(60));
    let running = server.serve(stdio()).await?;
    let cancel = running.cancellation_token();
    let signal_task = tokio::spawn(async move {
        wait_for_shutdown_signal().await;
        cancel.cancel();
    });
    let wait_res = running.waiting().await;
    signal_task.abort();
    lsp_reaper.abort();
    shell_reaper.abort();
    eval_reaper.abort();
    let _ = tokio::time::timeout(Duration::from_millis(1200), cleanup.shutdown()).await;
    wait_res?;
    Ok(())
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                match sigterm.as_mut() {
                    Some(s) => {
                        let _ = s.recv().await;
                    }
                    None => std::future::pending::<()>().await,
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn text_result_budgeted(label: &str, max_bytes: usize, result: Result<String>) -> CallToolResult {
    match result {
        Ok(text) => CallToolResult::success(vec![ContentBlock::text(budget_text_response(
            text, max_bytes, label,
        ))]),
        Err(err) => CallToolResult::error(vec![ContentBlock::text(format!("{err:#}"))]),
    }
}

fn json_result_budgeted(label: &str, max_bytes: usize, result: Result<Value>) -> CallToolResult {
    match result {
        Ok(value) => CallToolResult::success(vec![ContentBlock::text(budget_json_response(
            &value, max_bytes, label,
        ))]),
        Err(err) => CallToolResult::error(vec![ContentBlock::text(format!("{err:#}"))]),
    }
}
