# Architecture & Extraction Philosophy

## Why `omp-toolkit` v2.1 exists

[Oh My Pi (OMP)](https://github.com/can1357/oh-my-pi) (`v19.8.14`) is a batteries-included coding agent with high-performance Rust crates (`omp-ast`, `omp-xfs`, `omp-diff`, `omp-edit`, `omp-shell`, `omp-builtins`, `omp-vcs`, `omp-iso`, `omp-vfs`) paired with a tightly coupled TypeScript agent loop. Some OMP features intrinsically require owning the model loop (e.g., `Magic` edit's auxiliary model, `jfind`'s judge model, `TTSR` mid-stream token interception, `Advisor` sidecar turns, and `snapcompact` visual frame compaction).

`omp-toolkit` v2.1 extracts **all high-leverage deterministic engines** (14 MCP tools) that operate at 100% fidelity inside any external coding agent (Antigravity, Claude Code, Codex, Cursor, VS Code, etc.) — without dragging in OMP's TypeScript runtime or polluting workspaces:
- Zero-embedding incremental Tree-sitter repository index (`repo_index`: RRF hybrid search, Repo Map, symbol search, AST-chunk BM25F ranking, static cross-file references, and VCS-backed `blast_radius` impact analysis) cached outside the repo in SQLite+FTS5
- Session-wide anti-repeat-read `ReadLedger` (`UNCHANGED` capsules & `omp-diff` deltas) + multi-source `smart_read` (line selectors, line-invariant secret redaction `src/redact.rs`, file-bound pitfall hints, `[path#TAG]` hashline snapshots, `jaq` JSON/JSONL, read-only SQLite, archives, `pdf-inspector` PDF→Markdown, `.ipynb` notebooks)
- Native tree-sitter code intelligence (`code_summary` + `block_line`, `code_outline`, full-repo `ast_grep` & `ast_edit`)
- Atomic multi-file / multi-hunk + upstream `omp-edit` 5-mode editing (`hashline`, `apply_patch`, `patch`, `replace`, `sloppy`, `auto-generated-guard`, `.ipynb`, persistent `EditStore` registers/tags, and inline `verify`)
- Persistent warm LSP & DAP pools with automatic external-disk reconciliation
- Full-power embedded Bash 5.3 / Zsh 5.9 shell (`omp-shell` + `omp-builtins` in-process coreutils + 67 TOML minimizer pipelines + AST destructive-command guard)
- Persistent Python 3 / JavaScript (Bun/Node) Code-Mode REPL (`eval`) wired to an authenticated loopback `omp.*` bridge
- Cross-session SQLite+FTS5 project & global knowledge memory (`memory`, `mnemopi`-inspired, with `blake3` `stale_files` verification, `SessionStart` stale demotion, `audit`/`prune`/`export`, and file-bound `memory_hints` in `batch_edit`/`smart_read`/`blast_radius`) plus zero-token spontaneous experience distillation (`src/experience.rs`: `experience_signals` Rule-of-Two verified command promotion, 1-line `shell` `experience_hint`, `co_edit_edges` silent ranking priors, and `injected_count`/`useful_count` ROI self-pruning, opt-out via `OMP_DISABLE_AUTO_EXPERIENCE=1`)
- Native Rust Antigravity hooks (`session-start` `<=2400B` snapshot with 1-line `Verified:` commands, `pre-invocation` `<=700B` prompt-aware recall, and zero-token `post-turn` `Stop` hook returning `{}` in `<50ms`) plus universal `<=8.5 KB` serialized MCP response spill budgeting across all 14 tools and offline verification/ablation harnesses (`scripts/verify-release.sh`, `scripts/eval-ablation.sh`)

---

## System Architecture

```text
                       ┌─────────────────────────────────────────────────┐
                       │          Single Binary: omp-toolkit v2.0        │
                       │        (macOS / Linux / Windows native Rust)    │
                       ├────────────────────────┬────────────────────────┤
                       │   `omp-toolkit mcp`    │  `omp-toolkit <cmd>`   │
                       │ (Stdio MCP + 8.5KB cap)│ (CLI / setup / hook)   │
                       └───────────┬────────────┴───────────┬────────────┘
                                   │     100% in-process    │
                                   ▼                        ▼
┌───────────────────┬─────────────────────┬───────────────────────┬──────────────────────┐
│ src/code_ast.rs   │ src/lsp/* & dap/*   │ src/shell & src/eval  │ src/batch_edit.rs    │
│  code_summary     │  Warm LspPool       │  Persistent ShellPool │  Atomic multi-hunk   │
│   + block_line    │  Auto disk didChange│  Batch commands (x12) │  CRLF + ±50 drift    │
│  code_outline     │  $/progress & reload│  Persistent Py/JS REPL│ src/conflicts.rs     │
│  ast_grep/ast_edit│  55 LSP / 14 DAP    │  Loopback omp.* bridge│ src/session_start.rs │
└────────┬──────────┴──────────┬──────────┴───────────┬───────────┴──────────┬───────────┘
         │                     │                      │                      │
         ▼                     ▼                      ▼                      ▼
┌───────────────────┐ ┌─────────────────┐ ┌───────────────────────┐ ┌────────────────────┐
│ crates/ast + xfs  │ │   crates/diff   │ │ crates/shell + iso +  │ │ src/output_budget  │
│ + vfs (OMP 19.8.14)│ │ In-memory diff  │ │ builtins + vcs (19.8) │ │ <=8.5KB JSON/Text  │
│ 17 native grammars│ │ (zero /tmp)     │ │ Bash 5.3 + minimizer  │ │ spill-to-disk FIFO │
└───────────────────┘ └─────────────────┘ └───────────────────────┘ └────────────────────┘
```

---

## Key Engineering Decisions

1. **Single Binary, Zero Subprocess Forking for Core Engines**:
   `src/lib.rs` exposes every engine directly. `omp-toolkit mcp` calls `code_ast`, `batch_edit`, `lsp`, `dap`, `shell`, `eval`, `minimize`, and `conflicts` in-process, avoiding wrapper overhead and eliminating leaked `/tmp/omp-edit-*.patch` files.
2. **True Full-Repo AST Engine (`omp-ast` + `omp-xfs`)**:
   Uses `omp_ast::search::{discover, find_page, rewrite}` backed by `omp-xfs` parallel gitignore/worktree-aware directory walking with literal-brace glob normalization and cooperative yielding. `omp-ast` builds with `default-features = false` so 17 compiled native tree-sitter grammars work immediately without dragging in `wasmtime` / `cranelift`.
3. **Full Embedded Shell + Unified `omp-shell::minimizer`**:
   Integrates Oh My Pi `v19.8.14`'s `crates/shell`, `crates/builtins`, `crates/vcs`, and `crates/iso` directly so both persistent/batch `shell` runs and standalone `minimize_output` share the exact same Bash-syntax-aware minimizer (20+ Rust filters + 67 TOML pipelines), cross-platform in-process coreutils (`rg`, `fd`, `jq`, `sed`, `grep`, `awk`, `find`, `diff`, `perl`), and AST-based `analyze_approval` destructive-command guard.
4. **Loopback `omp.*` Code-Mode Bridge (`src/eval/`)**:
   Rust hosts persistent Python 3 and Bun/Node worker processes per `(root, lang, session_id)` with 20-minute idle reaping, RSS >2 GB warnings, timeout kill-and-reset recovery, and an authenticated `127.0.0.1` loopback bridge exposing `outline`, `summary`, `ast_grep`, `ast_edit`, `batch_edit`, `lsp`, `shell`, `read`, `minimize`, and `git_conflicts`.
5. **Universal MCP Response Budgeting (`src/output_budget.rs`)**:
   Every MCP tool return passes through `budget_text_response` or `budget_json_response` after serialization, accounting for JSON escaping so responses stay strictly `<=8.5 KB` (or caller's `max_bytes` on `shell`/`eval`) while preserving valid JSON and writing full payloads to a bounded 30-file FIFO spill directory.
6. **Host-Friendly Persistent LSP Pool (`src/lsp/`)**:
   Automatically reconciles external disk edits (`didChange` + `didSave`) before queries, tracks `$/progress` indexing state, exposes `reload`, guards untrusted repos with `OMP_LSP_DISABLE_PROJECT_CONFIG` / `OMP_LSP_DISABLE_LOCAL_BINARIES`, and auto-reaps idle servers.
7. **Unified Path Security (`src/path_guard.rs`) & Zero-Pollution Setup (`src/setup.rs`)**:
   Every file/directory operation enforces root containment and blocks `.git` metadata writes (`resolve_in_root`, `resolve_new_path_in_root`, `resolve_creatable_path_in_root`). `omp-toolkit setup` manages client MCP configs and Antigravity's native toggleable plugin (`plugin.json`, eager `mcp_config.json`, `SessionStart` `hooks.json`, `rules/AGENTS.md`, `SKILL.md`) without touching global `CLAUDE.md`, `AGENTS.md`, `GEMINI.md`, or Antigravity's `config.json`.
