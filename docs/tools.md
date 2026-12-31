# MCP Tools & CLI Reference

All **14 MCP tools** execute **in-process** inside the single `omp-toolkit` binary (no `/tmp` patch file leaks) and are protected by **universal MCP-layer output budgeting (`<=8.5 KB` serialized UTF-8 bytes by default)**. When a response exceeds the inline cap, the full untruncated payload is written to `~/.cache/omp-toolkit/spills/` (or `%LOCALAPPDATA%\omp-toolkit\spills\` / `$OMP_TOOLKIT_CACHE_DIR/spills`) and a valid JSON/text summary with `spill_path` is returned.

The CLI exposes matching commands backed by the exact same Rust modules.

---

## 1. `code_summary` — Tree-sitter AST-Folded Reading & Block Expansion

Two complementary low-token reading modes in one tool:
- **Folded summary mode (default)**: folds function/method bodies and long block comments into concise elision markers while preserving exact 1-based line numbers, with progressive BFS unfolding (`unfold_until_lines`).
- **Syntactic block mode (`block_line`)**: powered by `omp_ast::block` — given any 1-based line number, expands that complete tree-sitter block (including Rust outer `#[...]` attributes / `///` doc comments, JS/TS/Java/C++ doc comments, Vue SFC blocks, and Python/TS/Java decorators). If `block_line` lands inside a block or on a closing delimiter, it automatically resolves the tightest enclosing multi-line block.

**Parameters**
| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `root` | `string` (abs path) | required | Absolute project root directory. |
| `file` | `string` (rel path) | required | Project-relative source file. |
| `lang` | `string?` | auto | Explicit language alias (`rust`, `typescript`, `python`, `go`, `vue`, etc.). |
| `block_line` | `u32?` | none | 1-based line to expand into its complete tree-sitter syntactic block instead of folding the whole file. |
| `unfold_until_lines` | `u32?` | `120` | Target visible line budget for BFS unfolding (`0` = outermost fold only). |
| `unfold_limit_lines` | `u32?` | `240` | Hard ceiling for unfolded visible lines. |
| `min_body_lines` | `u32?` | `4` | Minimum node lines before folding a body. |
| `min_comment_lines` | `u32?` | `6` | Minimum lines before folding a block comment. |
| `compact` | `bool?` | `true` | `true` emits compact numbered lines; `false` emits structured JSON. |
| `force` | `bool?` | `false` | Bypass session ReadLedger cache and emit the full output. |
| `diff_only` | `bool?` | `true` | Emit a compact unified diff when the file changed since the last read in this session. |
| `hashline` | `bool?` | `false` | Prepend a `[path#TAG]` snapshot header registered in `EditStore` for `batch_edit(mode="hashline")`. |

**CLI**:
- `omp-toolkit summary src/code_ast.rs --unfold-until 120`
- `omp-toolkit summary src/code_ast.rs --block-line 135`

---

## 2. `code_outline` — Instant Tree-sitter Symbol Map

Lists top-level symbols (functions, structs, classes, interfaces, enums, methods, fields) with exact 1-based `start_line`/`end_line` and signatures — zero LSP startup cost.

**Parameters**: `root`, `file`, `lang?`, `types?: string[]`, `include_imports?: bool` (default `false`).

**CLI**: `omp-toolkit outline src/mcp.rs --type function`

---

## 3. `ast_grep` — Full-Repository Parallel AST Search

Uses `omp-ast` + `omp-xfs` parallel directory discovery (honoring `.gitignore`, linked Git worktree `info/exclude`, literal `{name}` brace globs, and skipping `node_modules`/`.git`) to search syntax patterns across an entire repository.

**Parameters**: `root`, `patterns: string[]`, `path?`, `lang?`, `selector?`, `include?`, `exclude?: string[]`, `strictness?` (`smart`|`cst`|`ast`|`relaxed`|`signature`), `hidden?`, `offset?` (`0`), `limit?` (`30`, 1–100).

**CLI**: `omp-toolkit ast-grep --pattern 'oldCall($$$ARGS)' --include 'src/**/*.ts'`

---

## 4. `ast_edit` — Full-Repository Parallel AST Rewrite

Applies ordered structural `{ pattern, rewrite }` rules across matching files, validates every rewritten file with tree-sitter before touching disk, and preserves original CRLF/LF line endings.

**Parameters**: same scoping fields as `ast_grep`, plus `rules: Array<{ pattern, rewrite }>`, `skip_overlaps?`, `max_replacements?` (`500`), `max_files?` (`100`), and `apply?` (default **`false`** for unified diff preview; `true` for atomic write).

**CLI**: `omp-toolkit ast-edit --pattern 'old($X)' --rewrite 'new($X)' [--apply]`

---

## 5. `batch_edit` — Atomic Multi-File / Multi-Hunk Text Editing

Replaces serial single-file text edits with a single atomic multi-file batch supporting arbitrary source, Vue/HTML/CSS, Markdown, JSON/YAML, and config files, with optional post-edit verification via `omp-shell` + automatic output minimization.

**Parameters**
| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `root` | `string` (abs path) | required | Absolute project root directory. |
| `mode` | `string?` | `"hunks"` | `"hunks"` (default literal multi-hunk mode) or upstream `omp-edit` modes: `"hashline"`, `"apply_patch"`, `"patch"`, `"replace"`, `"sloppy"`. |
| `payload` | `string?` | none | Raw edit script or JSON payload when using an `omp-edit` mode (`[path#TAG]\nPUT ...`, `*** Begin Patch`, etc.). |
| `edits` | `FileEditSpec[]?` | `[]` | 1–50 entries for `"hunks"` mode; each provides `path` plus `create` (with optional `overwrite?: bool`) XOR non-empty `hunks`. Transparently supports `.ipynb` notebooks. |
| `allow_generated` | `bool?` | `false` | Override the default `auto-generated-guard` that blocks edits to `*.pb.go`, `DO NOT EDIT`, etc. |
| `dry_run` | `bool?` | `false` | Validate and preview diffs without modifying disk. |
| `best_effort` | `bool?` | `false` | When `false`, any validation error aborts all writes atomically; when `true`, valid files are written and per-file errors are returned. |
| `diff` | `bool?` | `dry_run` | Include per-file unified diffs in the response. |
| `verify` | `string?` | none | Optional shell command executed inside `root` via embedded `omp-shell` (auto-minimized) after successful writes. |
| `verify_timeout_sec` | `u64?` | `60` | Timeout in seconds for `verify` (1–150). |

**CLI**: `omp-toolkit batch-edit --file edits.json [--dry-run] [--best-effort] [--diff] [--verify "cargo check"]`

---

## 6. `lsp` — Persistent Workspace LSP Pool

Reuses warm language servers per `(server, workspace_root)` across tool calls, automatically reconciles external disk edits (`didChange` + `didSave`), tracks `$/progress` indexing state, and supports security switches (`OMP_LSP_DISABLE_PROJECT_CONFIG=1`, `OMP_LSP_DISABLE_LOCAL_BINARIES=1`). Idle servers shut down automatically after **15 minutes** (`900000` ms) by default.

**Actions**
| `action` | Key Parameters | Behavior |
| --- | --- | --- |
| `status` | `root` | Lists warm pool connections (with indexing status) and locally installed servers matching project markers. |
| `diagnostics` | `root`, `file` or `files` | Pulls `textDocument/diagnostic` or waits for debounced `publishDiagnostics` from primary server + linters. |
| `definition`, `references`, `hover`, `type_definition`, `implementation` | `root`, `file`, (`symbol` and/or `line` + `column`) | Navigates or inspects types. Passing `symbol` (or `name#2` + `line`) resolves UTF-16 columns automatically. |
| `symbols` | `root`, `file` | Hierarchical document symbols from the language server. |
| `workspace_symbols` | `root`, `query` | Searches symbols across the whole workspace. |
| `code_actions` | `root`, `file`, (`symbol` / `line`) | Lists quick fixes and refactors available at the target range. |
| `rename` | `root`, `file`, `symbol`/`line`, `new_name`, `apply?` | Cross-file semantic rename. Default `apply: false` previews unified diff; `apply: true` writes atomically. |
| `rename_file` | `root`, `file`, `new_name`, `apply?` | Queries `workspace/willRenameFiles` to update imports/re-exports, previews diff by default, or moves file + applies edits atomically. |
| `reload` | `root` | Restarts warm language servers associated with `root` cleanly (useful after branch switches or dependency installs). |
| `shutdown` | `root` | Gracefully stops all warm language servers in the pool. |

**CLI**: `omp-toolkit lsp status`, `omp-toolkit lsp diagnostics src/main.rs`, `omp-toolkit lsp-install [--list|--only ts,vue,go,rust]`

---

## 7. `shell` — Embedded Persistent & Batch Bash 5.3 / Zsh 5.9 Engine

Powered by Oh My Pi's `omp-shell` + `omp-builtins` (in-process cross-platform `rg`, `fd`, `jq`, `sed`, `grep`, `awk`, `find`, `diff`, `perl`), automatic `omp-shell::minimizer` compression, AST destructive-command guard (`analyze_approval`), and `<=8.5 KB` inline output budgeting with disk spill.

**Parameters**
| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `action` | `string?` | `"run"` | `run`, `sessions`, `reset`, or `close`. |
| `root` | `string` (abs path) | required | Absolute project root directory. |
| `command` | `string?` | — | Single command run in a persistent session (preserves `cwd`, env vars, functions, aliases). |
| `commands` | `BatchShellItem[]?` | — | Concurrent batch mode: 1–12 independent `{ name?, command, cwd?, timeout_sec? }` entries. |
| `session_id` | `string?` | `"default"` | Persistent session identifier. |
| `cwd` | `string?` | `root` | Optional relative or in-root working directory. |
| `env` | `Record<string,string>?` | none | Optional environment variables for this run. |
| `timeout_sec` | `u64?` | `60` | Timeout in seconds (1–600). |
| `minimize` | `bool?` | `true` | Apply `omp-shell::minimizer` automatically. |
| `max_bytes` | `usize?` | `8500` | Inline UTF-8 byte ceiling (500–32000) before spilling to disk. |
| `allow_destructive` | `bool?` | `false` | Override AST destructive-command guard (blocks `rm -rf /`, `rm -rf .git`, `git push --force`, `git reset --hard`, `git clean -f`, fork bombs, etc.). |
| `track_changes` | `bool?` | `false` | Snapshot `git status --porcelain` before vs. after execution and report `changed_files`. |

**CLI**: `omp-toolkit shell "cargo test" [--cwd sub] [--no-minimize] [--track-changes] [--json]`

---

## 8. `eval` — Persistent Python / JavaScript Code-Mode REPL

Maintains persistent Python 3 or JavaScript (Bun/Node >= 20) kernels per `(root, lang, session_id)` whose variables survive across turns, exposing `ROOT` and an authenticated loopback `omp` helper (`outline`, `summary`, `ast_grep`, `ast_edit`, `batch_edit`, `lsp`, `shell`, `read`, `minimize`, `git_conflicts`). Timed-out kernels are killed and recreated cleanly; RSS > 2 GB emits a `memory_warning`.

**Parameters**
| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `action` | `string?` | `"run"` | `run`, `sessions`, `reset`, or `close`. |
| `root` | `string` (abs path) | required | Absolute project root directory. |
| `lang` | `string?` | `"py"` | `"py"` (Python 3) or `"js"` (Bun / Node.js >= 20). |
| `code` | `string?` | — | Code cell to execute (top-level `await`, trailing expression return, and top-level bindings persist across cells in both Python and JS). |
| `session_id` | `string?` | `"default"` | Persistent kernel session ID. |
| `timeout_sec` | `u64?` | `30` | Per-cell timeout in seconds (1–300). |
| `max_bytes` | `usize?` | `8500` | Inline UTF-8 byte ceiling (500–32000) before spilling to disk. |
| `track_changes` | `bool?` | `false` | Report Git `changed_files` detected before vs. after execution. |

**CLI**: `omp-toolkit eval "len(omp.outline('src/mcp.rs')['items'])" [--lang py|js] [--track-changes] [--json]`

---

## 9. `debug` — Persistent Multi-Session DAP Debugger

Maintains live debug sessions inside the MCP server process across turns, supporting both **stdio** adapters (`lldb-dap`, `gdb -i dap`, `debugpy`, etc.) and **TCP socket** adapters (`dlv dap`, `codelldb --port 0`). Built-in catalog: **14 DAP adapters** from Oh My Pi's `defaults.json`.

**Actions**: `adapters`, `sessions`, `launch`, `attach`, `set_breakpoint`, `remove_breakpoint`, `continue`, `pause`, `step_over`, `step_in`, `step_out`, `threads`, `stack_trace`, `scopes`, `variables`, `evaluate`, `output`, `terminate`.

**CLI**: `omp-toolkit debug-adapters`

---

## 10. `minimize_output` — Command-Aware CLI Output Minimizer

Powered directly by `omp-shell::minimizer` (20+ Rust filters + 67 declarative TOML pipelines adapted from OMP/RTK) covering `cargo`, `git`, `pytest`, `jest`, `vitest`, `tsc`, `eslint`, `ruff`, `go`, `docker`, `kubectl`, `gradle`, `maven`, `dotnet`, `rspec`, `terraform`, etc., including non-zero exit codes.

**Parameters**: `command`, `exit_code?` (`0`), `output?` XOR (`root` + `file`), `min_chars?` (`0`).

**CLI**: `cargo test 2>&1 | omp-toolkit minimize --cmd "cargo test" --exit-code 101`

---

## 11. `git_conflicts` — Full-Repository Git Merge Conflict Scanner & Structured Resolver

Uses `omp-xfs` parallel gitignore-aware walking to detect strict column-0 Git conflict blocks (`<<<<<<<` / optional diff3 `|||||||` / `=======` / `>>>>>>>`), and resolves individual or batched conflicts cleanly while preserving CRLF line endings.

**Actions**:
- `scan`: Scans `file`, subdirectory, or full `root`, returning 1-based conflict indices, line ranges, branch labels, and `ours` / `base` / `theirs` sections.
- `resolve`: Resolves one conflict (`index` + `choice`), all conflicts in `file` (`all: true` + `choice`), or batched `resolutions: [{ index, choice, custom_text? }]`. Supports `ours`, `theirs`, `base`, `both`, `both_reverse`, `delete`, `custom` (expanding `@ours`/`@theirs`/`@base`/`@both`). Defaults to `apply: false` (unified diff preview); `apply: true` writes atomically.

**CLI**:
- `omp-toolkit conflicts scan`
- `omp-toolkit conflicts resolve src/app.rs --index 1 --choice ours [--apply]`

---

## 12. `repo_index` — Zero-Embedding Incremental Repository Index

Maintains an external SQLite+FTS5 AST-chunk, symbol & import cache under `~/.cache/omp-toolkit/indexes/` (keyed by canonical root, fast-skipping unchanged files via `(mtime, size, blake3)`) with zero embedding models or repo pollution:
- `search`: one-stop multi-way Reciprocal Rank Fusion (RRF) fusing AST-chunk BM25F (`chunks_search`, with `camelCase`/`snake_case` + CJK 2-char bigrams), cross-repo symbols (`symbols_search`), and zero-wait warm `LspPool` `workspace/symbol` hits (`<= 250ms`, never starting cold servers), returning ready-to-read AST block spans (`start_line..end_line`).
- `map`: architectural Repo Map ranked by a directed Def->Ref dependency graph & Personalized PageRank (supports `path`, `languages`, `focus_files`, `focus_query`, `max_bytes`).
- `symbols`: sub-millisecond cross-repo symbol lookup (exact/prefix/camelCase/CJK/FTS5, filterable by `kind`, `exported_only`, `path`, `languages`).
- `rank`: `<5ms` AST-chunk BM25F file & passage window ranking (`query` / `keywords`, reading only top-K winning files from disk).
- `references`: fast static cross-file symbol usages without LSP startup (uncapped up to 4,096 unique identifiers per file).
- `blast_radius`: deterministic change impact analysis over uncommitted VCS diffs (or `query: "HEAD~1"` / `"staged"`, or explicit `focus_files`), mapping modified diff lines to AST symbols, external callers, affected test files, non-symbol contract/CI/schema risks (`non_symbol_risks`), high-confidence co-edited siblings (`co_edited_files`), and file-bound `memory` warnings.
- `refresh` / `status` / `clear`: cache maintenance.

**CLI**: `omp-toolkit index search --query "ReadLedger diff"`, `omp-toolkit index blast_radius --root .`, `omp-toolkit index map --root . --focus-query "repo_index"`, `omp-toolkit index symbols --query "OmpMcpServer"`

---

## 13. `smart_read` — Multi-Source Selector Reader & Session ReadLedger

Unified reader wired to the shared session `ReadLedger` (returns compact `UNCHANGED` capsules or `UPDATED DIFF` deltas on repeats; `force: true` bypasses), automatic line-invariant secret/private-key/`.env` redaction (`redact_secrets`, default `true`, env override `OMP_DISABLE_REDACT=1`), file-bound `pitfall` memory hints, and `EditStore` (`[path#TAG]` hashline snapshots; skipped whenever a slice is redacted):
- Multi-range & tail line selectors (`selector: "1-40,120-160,-20"`, `":raw"`).
- In-process `jaq` JSON / JSONL queries (`json_query`).
- Read-only SQLite schema & `SELECT` inspection (`sqlite_query`).
- Cached `.zip` / `.tar` / `.tar.gz` / `.tgz` member listing & reading (`archive_member`).
- Native `pdf-inspector` PDF-to-Markdown conversion with OCR page reporting (`pages`).
- Jupyter `.ipynb` clean cell projection.
- `ledger_action`: `"status"` or `"clear"`.

**CLI**: `omp-toolkit read Cargo.toml --selector "1-20"`, `omp-toolkit read .env --no-redact`, `omp-toolkit read data.json --json-query ".items[0]"`

---

## 14. `memory` — Cross-Session SQLite FTS5 Project & Global Memory

Inspired by upstream `mnemopi`: persists architecture, convention, pitfall, decision, workflow, and fact notes in `~/.cache/omp-toolkit/memory.sqlite` (`OMP_MEMORY_DB` override), with `camelCase`/stem/CJK recall, `project` / `project_and_global` / `global` scopes, automatic **`blake3` `stale_files`** detection, `SessionStart` stale demotion, and file-bound `memory_hints` surfaced in `batch_edit`, `smart_read`, and `repo_index(blast_radius)`.

**Actions**: `retain`, `recall`, `list`, `edit`, `forget`, `stats` (including `auto_memories`, `draft_signals`, `co_edit_edges`, `total_injections`, `total_useful_hits`), `audit` (stale/missing/unused/duplicate/`low_roi` health check), `prune` (dry-run default; `apply: true` deletes), `export` (grouped Markdown). Set `OMP_DISABLE_AUTO_EXPERIENCE=1` to opt out of automatic experience capture, hints, co-edit priors, and ROI maintenance.

**CLI**: `omp-toolkit memory retain --title "..." --content "..." --file src/lib.rs`, `omp-toolkit memory audit`, `omp-toolkit memory prune --prune-missing [--apply]`, `omp-toolkit memory export > notes.md`

---

## Utility CLI Subcommands

- `omp-toolkit session-start`: Native Antigravity `SessionStart` hook emitting `<=2400` UTF-8 bytes with Git summary, project markers, compact 1-line `Verified:` commands (`<=140B` when promoted), cached `repo_index` summary, top `memory` briefs (with `[stale]` badge), nested `AGENTS.md` discovery (depth 1..=4), noise-filtered 2-level layout, and `>24 KB` rule truncation warning. Always exits 0.
- `omp-toolkit pre-invocation`: Native Antigravity `PreInvocation` hook auto-recalling prompt-relevant project/global memories (`<=700B`) at most once per unique `(conversationId, lastUserInput)` so multi-step tool loops never duplicate context or bust prompt cache. Always exits 0.
- `omp-toolkit post-turn`: Native Antigravity `Stop` hook for zero-token turn-end experience consolidation (`<=250ms` budget, unconditionally returns `{}` so it never triggers an extra LLM turn): incrementally harvests workspace co-edit pairs from `transcriptPath` via per-conversation byte-offset cursors and demotes noisy low-ROI auto memories (`injected_count >= 10 && useful_count == 0`).
- Verification & ablation scripts: `./scripts/verify-release.sh` (end-to-end release checks with formula-safe TSV output) and `./scripts/eval-ablation.sh [--baseline|--transcripts|--all]` (offline Context Byte Tax + Baseline-vs-Treatment ablation benchmark + read-only local transcript waste audit).
- Automatic LSP pre-warm & post-edit diagnostics: `smart_read` and `code_summary` silently pre-warm matching local project language servers in the background, and `batch_edit` / `ast_edit` automatically attach bounded warm `lsp_diagnostics` after writes (`diagnostics: false` or `OMP_DISABLE_AUTO_LSP=1` to opt out).
- `omp-toolkit setup`: Detect (`--client list`), preview (`--dry-run` / `--print <client>`), configure (`--client antigravity|auto|...`), or cleanly remove (`--remove`) integrations across 17 AI coding clients.
- `omp-toolkit languages`: List all built-in tree-sitter AST languages.
