//! In-process stdio MCP server exposing 11 high-signal OMP tools:
//! `code_summary`, `code_outline`, `ast_grep`, `ast_edit`, `batch_edit`, `lsp`,
//! `shell`, `eval`, `debug`, `minimize_output`, and `git_conflicts`.

use std::{sync::Arc, time::Duration};

use anyhow::Result;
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
    minimize::{self, MinimizeInput},
    output_budget::{DEFAULT_INLINE_MAX_BYTES, budget_json_response, budget_text_response},
    shell::{self, ShellInput, ShellPool},
};

#[derive(Clone)]
pub struct OmpMcpServer {
    lsp_pool: Arc<LspPool>,
    dap_manager: Arc<DapManager>,
    shell_pool: Arc<ShellPool>,
    eval_pool: Arc<EvalPool>,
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
        let eval_pool = Arc::new(EvalPool::new(Arc::clone(&lsp_pool), Arc::clone(&shell_pool)));
        Self {
            lsp_pool,
            dap_manager: Arc::new(DapManager::new()),
            shell_pool,
            eval_pool,
            tool_router: Self::tool_router(),
        }
    }

    pub async fn shutdown(&self) {
        self.eval_pool.shutdown_all().await;
        self.shell_pool.shutdown_all().await;
        self.lsp_pool.shutdown_all().await;
        self.dap_manager.shutdown_all().await;
    }
}

#[tool_router]
impl OmpMcpServer {
    #[tool(
        description = "Read a large source file as a tree-sitter AST-folded structural summary with line numbers and progressive BFS unfolding (`unfold_until_lines`), OR pass `block_line` to expand a single full syntactic block (including attributes/doc comments/decorators) with exact line numbers.",
        annotations(read_only_hint = true)
    )]
    async fn code_summary(&self, Parameters(input): Parameters<SummaryInput>) -> CallToolResult {
        let res = tokio::task::spawn_blocking(move || code_ast::code_summary(input))
            .await
            .map_err(anyhow::Error::from)
            .and_then(|inner| inner);
        text_result_budgeted("code_summary", DEFAULT_INLINE_MAX_BYTES, res)
    }

    #[tool(
        description = "List top-level symbols (functions, structs, classes, interfaces, methods) and their line ranges in a source file using tree-sitter — instant, zero LSP startup overhead.",
        annotations(read_only_hint = true)
    )]
    async fn code_outline(&self, Parameters(input): Parameters<OutlineInput>) -> CallToolResult {
        let res = tokio::task::spawn_blocking(move || code_ast::code_outline(input))
            .await
            .map_err(anyhow::Error::from)
            .and_then(|inner| inner);
        json_result_budgeted("code_outline", DEFAULT_INLINE_MAX_BYTES, res)
    }

    #[tool(
        description = "Full-repository parallel AST structural search via tree-sitter & ast-grep. Supports directory/glob scoping, automatic language detection, multiple patterns, metavariable captures, and pagination.",
        annotations(read_only_hint = true)
    )]
    async fn ast_grep(&self, Parameters(input): Parameters<AstGrepInput>) -> CallToolResult {
        json_result_budgeted("ast_grep", DEFAULT_INLINE_MAX_BYTES, code_ast::ast_grep(input).await)
    }

    #[tool(
        description = "Full-repository parallel AST structural rewrite with post-rewrite tree-sitter syntax validation. Defaults to `apply: false` (returns unified diff preview without modifying disk); set `apply: true` to write atomically."
    )]
    async fn ast_edit(&self, Parameters(input): Parameters<AstEditInput>) -> CallToolResult {
        json_result_budgeted("ast_edit", DEFAULT_INLINE_MAX_BYTES, code_ast::ast_edit(input).await)
    }

    #[tool(
        description = "Atomic multi-file / multi-hunk text editing with CRLF preservation, ±50-line drift auto-recovery, `create` + `overwrite`, `dry_run`, `best_effort`, unified `diff`, and optional post-edit `verify` via embedded `omp-shell` with automatic output minimization."
    )]
    async fn batch_edit(&self, Parameters(input): Parameters<BatchEditInput>) -> CallToolResult {
        json_result_budgeted(
            "batch_edit",
            DEFAULT_INLINE_MAX_BYTES,
            batch_edit::execute(&self.shell_pool, input).await,
        )
    }

    #[tool(
        description = "Persistent workspace LSP code intelligence (reuses warm language servers and auto-syncs external disk edits). Actions: `status`, `diagnostics`, `definition`, `references`, `hover`, `type_definition`, `implementation`, `symbols`, `workspace_symbols`, `code_actions`, `rename` (diff preview / `apply: true`), `rename_file` (updates imports via willRenameFiles), `reload`, `shutdown`."
    )]
    async fn lsp(&self, Parameters(input): Parameters<LspInput>) -> CallToolResult {
        json_result_budgeted("lsp", DEFAULT_INLINE_MAX_BYTES, lsp::execute(&self.lsp_pool, input).await)
    }

    #[tool(
        description = "Full-power embedded Bash 5.3 / Zsh 5.9 shell with persistent sessions (preserves cwd/env/aliases), in-process cross-platform coreutils (rg, fd, jq, sed, grep, awk, find, diff, perl), concurrent batch `commands` mode, automatic OMP output minimization, <=8.5 KB inline cap with disk spill, AST destructive-command guard, and optional Git change tracking."
    )]
    async fn shell(&self, Parameters(input): Parameters<ShellInput>) -> CallToolResult {
        let budget = input
            .max_bytes
            .unwrap_or(DEFAULT_INLINE_MAX_BYTES)
            .clamp(500, 32_000);
        json_result_budgeted("shell", budget, shell::execute(&self.shell_pool, input).await)
    }

    #[tool(
        description = "Persistent Code-Mode REPL (`lang`: `py` for Python 3 or `js` for Bun/Node) whose variables survive across turns. Exposes `ROOT` and `omp` (`outline`, `summary`, `ast_grep`, `ast_edit`, `batch_edit`, `lsp`, `shell`, `read`, `minimize`, `git_conflicts`) for single-turn multi-step code analysis, data processing, and verification with <=8.5 KB inline output budgeting."
    )]
    async fn eval(&self, Parameters(input): Parameters<EvalInput>) -> CallToolResult {
        let budget = input
            .max_bytes
            .unwrap_or(DEFAULT_INLINE_MAX_BYTES)
            .clamp(500, 32_000);
        json_result_budgeted("eval", budget, eval::execute(&self.eval_pool, input).await)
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
        json_result_budgeted("git_conflicts", DEFAULT_INLINE_MAX_BYTES, conflicts::execute(input).await)
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for OmpMcpServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("omp-toolkit", env!("CARGO_PKG_VERSION")))
            .with_instructions(
                "Full-power Oh My Pi MCP server (universal <=8.5 KB inline spill budgeting across all 11 tools): use `code_summary` (with optional `block_line` expansion) and `code_outline` for low-token code reading, `ast_grep`/`ast_edit` for repo-wide structural search & refactors (dry-run by default), `batch_edit` for atomic multi-file/multi-hunk text edits with optional inline `verify`, `lsp` for persistent IDE diagnostics/navigation/rename/reload, `shell` for persistent or batch embedded Bash 5.3 execution with automatic output minimization and AST safety guard, `eval` for persistent Python/JS Code Mode with in-process `omp.*` helpers, `debug` for live DAP debugging, `minimize_output` to compact noisy logs, and `git_conflicts` to resolve merge conflicts cleanly.",
            )
    }
}

/// Serve the MCP server over stdio until EOF, then shut down all warm LSP/DAP/Shell/Eval processes.
pub async fn serve_stdio() -> Result<()> {
    let server = OmpMcpServer::new();
    let cleanup = server.clone();
    let lsp_reaper = server.lsp_pool.spawn_idle_reaper(Duration::from_secs(60));
    let shell_reaper = server.shell_pool.spawn_idle_reaper(Duration::from_secs(60));
    let eval_reaper = server.eval_pool.spawn_idle_reaper(Duration::from_secs(60));
    let running = server.serve(stdio()).await?;
    let wait_res = running.waiting().await;
    lsp_reaper.abort();
    shell_reaper.abort();
    eval_reaper.abort();
    cleanup.shutdown().await;
    wait_res?;
    Ok(())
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
