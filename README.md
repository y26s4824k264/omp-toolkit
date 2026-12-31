# OMP Toolkit

English · [简体中文](README.zh-CN.md)

A full-power, single-binary Rust extraction of [Oh My Pi](https://github.com/can1357/oh-my-pi) (`v19.8.14`)'s core engines — natively supporting **Windows**, **macOS**, and **Linux** (`x64` & `arm64`), and plugging cleanly into **Antigravity (AGY)**, **ChatGPT Desktop / Codex**, **WorkBuddy**, **CodeBuddy**, **Trae**, **Qoder**, **Tongyi Lingma**, **Claude Code**, **Cursor**, **VS Code / GitHub Copilot**, **Claude Desktop**, **Windsurf**, **Kiro**, **Cline**, **Roo Code**, **Zed**, and any stdio MCP client.

- **Cross-platform single native binary**: macOS (`arm64`/`x64`), Linux (`x64`/`arm64`), and Windows (`x64`/`arm64`) — embeds Oh My Pi's Bash 5.3 / Zsh 5.9 engine (`omp-shell`), 67+ cross-platform in-process coreutils (`omp-builtins`), AST/LSP/DAP/`omp-edit` engines, zero-embedding incremental SQLite+FTS5 `repo_index`, anti-repeat-read `ReadLedger`, multi-source `smart_read`, cross-session SQLite FTS5 `memory`, native `SessionStart` workspace snapshot hook, and persistent Code-Mode `eval` bridge.
- **Automatic full language-server provisioning**: `install.sh` / `install.ps1` and `omp-toolkit lsp-install` automatically provision 18 mainstream language servers (TypeScript/JS, Vue 3, HTML/CSS/JSON/ESLint, Python Pyright + Ruff, YAML, Bash, Dockerfile, Tailwind CSS, Svelte, Astro, GraphQL, Prisma, Emmet, Vim, PHP, Go `gopls`, Rust `rust-analyzer`) into an isolated managed directory (pass `--without-lsp` to skip).
- **In-process MCP & CLI with universal spill protection**: zero `/tmp` patch leaks, universal `<=8.5 KB` serialized MCP response budgeting with disk spill across all 14 tools, and AST destructive-command safety guards.
- **Non-intrusive setup**: never edits your global `CLAUDE.md`, `AGENTS.md`, or `GEMINI.md`; structural rewrites and conflict resolutions default to dry-run unified diff preview (`apply: false`).
- **Built-in one-click setup & rollback**: `omp-toolkit setup` configures or cleanly removes integrations across 17 supported international & Chinese AI clients.

---

## Core Capabilities (14 MCP Tools)

| Tool | Read / Write | What it extracts from Oh My Pi (`v19.8.14`) & v2.2 extensions |
| --- | --- | --- |
| `repo_index` | Read-only (cached) | Zero-embedding incremental Tree-sitter index stored outside the repo in SQLite+FTS5 (`mtime`+`blake3` fast-skip): one-stop multi-way RRF **Hybrid Search** (`search`, fusing AST-chunk BM25F + CJK bigrams + symbols + zero-wait warm LSP + silent co-edit priors), Personalized PageRank **Repo Map** (`map`), sub-ms **Symbol Search** (`symbols`), AST-chunk BM25F **File & Passage Ranking** (`rank`), static **References** (`references`), and VCS-backed deterministic change impact analysis (**`blast_radius`**, including non-symbol contract/CI/schema risks and co-edited siblings). |
| `smart_read` | Read-only | Multi-source reader with session **ReadLedger** dedup (`UNCHANGED` capsules & `UPDATED DIFF` deltas), automatic secret/private-key/`.env` redaction (`redact_secrets`), file-bound pitfall hints, and `[path#TAG]` hashline snapshots: multi-range & tail selectors (`1-40,120-160,-20`), in-process `jaq` JSON/JSONL slicing, read-only SQLite schemas/`SELECT`, cached `.zip`/`.tar`/`.tar.gz` inspection, native `pdf-inspector` PDF→Markdown, and `.ipynb` cell projection. |
| `code_summary` | Read-only | Tree-sitter AST-folded reading with progressive BFS unfolding (`unfold_until_lines`) **and** syntactic block expansion (`block_line`, including Rust `#[...]`/`///`, JS/TS/Java/C++ doc comments, Vue SFC blocks, and decorators), wired to session **ReadLedger** + optional `hashline: true` tagging. |
| `code_outline` | Read-only | Instant tree-sitter symbol map (functions, structs, classes, interfaces, methods & exact line ranges) with zero LSP startup cost, wired to session **ReadLedger**. |
| `ast_grep` | Read-only | Full-repository parallel AST search (`omp-ast` + `omp-xfs`) with `.gitignore`/worktree awareness, globs, automatic per-file language detection, multi-pattern captures, and pagination. |
| `ast_edit` | Dry-run default | Full-repository parallel AST structural rewrites with mandatory post-rewrite tree-sitter syntax checks. Previews unified diff (`apply: false`) or writes atomically (`apply: true`). |
| `batch_edit` | Atomic multi-file | Atomic multi-file / multi-hunk text editing (`mode`: `hunks` default, or upstream `omp-edit` `hashline`/`apply_patch`/`patch`/`replace`/`sloppy` via `payload`), `auto-generated-guard` (`allow_generated`), automatic file-bound `memory_hints`, `.ipynb` editing, persistent hashline tags & `@register` clipboard, CRLF preservation, `±50`-line drift auto-recovery, unified `diff`, and optional post-edit `verify` via embedded `omp-shell`. |
| `lsp` | Persistent pool | Cross-platform warm LSP pool (auto-syncs external edits, `$/progress` awareness, security toggles, idle reaping) supporting 14 actions (`status` through `rename_file`, `reload`, `shutdown`). |
| `shell` | Persistent + Batch | Full-power embedded Bash 5.3 / Zsh 5.9 engine (`omp-shell` + `omp-builtins`: in-process `rg`, `fd`, `jq`, `sed`, `grep`, `awk`, `find`, `diff`, `perl`) with persistent `cwd`/env sessions, concurrent batch `commands` (up to 12), auto-minimizer, `<=8.5 KB` inline cap, AST destructive-command guard, optional Git change tracking, and zero-token failure-fingerprint `experience_hint` recovery. |
| `eval` | Persistent Code Mode | Persistent cross-platform Python 3 and JavaScript (Bun/Node) REPL wired to an authenticated loopback `omp.*` bridge (`repo_index`, `smart_read`, `memory`, `outline`, `summary`, `ast_grep`, `ast_edit`, `batch_edit`, `lsp`, `shell`, `read`, `minimize`, `git_conflicts`). |
| `memory` | SQLite FTS5 | Cross-session project & global knowledge bank (`mnemopi`-inspired) with `camelCase`/`snake_case`/stem/CJK recall, importance × recency × BM25 ranking, automatic `blake3` **`stale_files`** verification with `SessionStart` stale demotion, zero-token spontaneous experience distillation (`experience_signals` Rule-of-Two promotion, `co_edit_edges`, ROI tracking), plus **`audit`** (including `low_roi`), dry-run-default **`prune`**, and Markdown **`export`**. |
| `debug` | Persistent sessions | Cross-platform multi-session DAP debugger using OMP's 14-adapter `defaults.json` (stdio & TCP socket adapters). |
| `minimize_output` | Read-only | Command-aware output minimizer powered by `omp-shell::minimizer` (20+ Rust filters + 67 TOML pipelines). |
| `git_conflicts` | Dry-run default | Parallel full-repo scan for 2-way & diff3 3-way Git conflict markers, plus structured batch resolution, CRLF-safe, diff preview by default. |

---

## Supported AI Coding Software (17 Targets)

| Software | One-Click Command | Integration Method |
| --- | --- | --- |
| **Google Antigravity (AGY)** | `./install.sh --client antigravity` | Self-sufficient native toggleable plugin at `~/.gemini/config/plugins/omp-toolkit/` (`plugin.json` + 7-tool eager / 8-tool lazy `mcp_config.json` + native `SessionStart`, `PreInvocation`, and zero-token `Stop` (`post-turn`) `hooks.json` + `rules/AGENTS.md` + `SKILL.md`) |
| **Antigravity (MCP only)** | `./install.sh --client antigravity-mcp` | Global `~/.gemini/config/mcp_config.json` |
| **WorkBuddy (Tencent)** | `./install.sh --client workbuddy` | `~/.workbuddy-ai/mcp.json` (or shared `~/.codebuddy/.mcp.json`) with `type: stdio`; also `--print workbuddy` for UI Connectors |
| **CodeBuddy (Tencent)** | `./install.sh --client codebuddy` | `~/.codebuddy/.mcp.json` (`mcpServers.omp`, `type: stdio`) |
| **Trae / Trae CN (ByteDance)** | `./install.sh --client trae` | `~/.trae/mcp.json` (or `~/.trae-cn/mcp.json`) |
| **Qoder (Alibaba Cloud)** | `./install.sh --client qoder` | Merges `mcpServers.omp` into `~/.qoder/settings.json` (preserves all other settings) |
| **Tongyi Lingma (Alibaba)** | `omp-toolkit setup --print lingma` | Prints `mcpServers` JSON for IDE sidebar **Personal Settings → MCP → Manual** |
| **Claude Code** | `./install.sh --client claude-code` | `claude mcp add --scope user --transport stdio omp -- <bin> mcp` |
| **ChatGPT Desktop / Codex** | `./install.sh --client codex` *(or `chatgpt`)* | Comment-preserving atomic TOML update of `[mcp_servers.omp]` in `~/.codex/config.toml` (works even without `codex` on PATH) |
| **Cursor** | `./install.sh --client cursor` | `~/.cursor/mcp.json` (`mcpServers.omp`) |
| **VS Code / GitHub Copilot** | `./install.sh --client vscode` | User `Code/User/mcp.json` (`servers.omp`) |
| **Claude Desktop** | `./install.sh --client claude-desktop` | `claude_desktop_config.json` (`mcpServers.omp`) |
| **Windsurf** | `./install.sh --client windsurf` | `~/.codeium/windsurf/mcp_config.json` (`mcpServers.omp`) |
| **Kiro (AWS)** | `./install.sh --client kiro` | `~/.kiro/settings/mcp.json` (`mcpServers.omp`) |
| **Cline (VS Code)** | `./install.sh --client cline` | `globalStorage/saoudrizwan.claude-dev/settings/cline_mcp_settings.json` |
| **Roo Code (VS Code)** | `./install.sh --client roo-code` | `globalStorage/rooveterinaryinc.roo-cline/settings/mcp_settings.json` |
| **Zed** | `omp-toolkit setup --print zed` | Prints `context_servers.omp` JSONC snippet |

> Full client paths, GUI `PATH` handling, and rollback instructions: [docs/clients.md](docs/clients.md)

---

## Quick Start

Requires Rust (the pinned nightly in [rust-toolchain.toml](rust-toolchain.toml) is needed by upstream `xutf`'s `portable_simd`).

### Build & install binary only

```sh
./install.sh
# Binary installed to ~/.local/bin/omp-toolkit
```

### Inspect detected AI clients & preview changes (no disk writes)

```sh
omp-toolkit setup --client list
omp-toolkit setup --client auto --dry-run
```

### One-click build, install & connect

```sh
# macOS / Linux
./install.sh --client antigravity
./install.sh --client antigravity --client claude-code --client cursor
./install.sh --client auto
```

```powershell
# Windows PowerShell
.\install.ps1 -Client antigravity
.\install.ps1 -Client auto -DryRun
```

### Clean uninstall from any client

```sh
omp-toolkit setup --client antigravity --remove
omp-toolkit setup --client cursor --remove
```

`install.sh` and `install.ps1` automatically run `omp-toolkit lsp-install` to provision the full managed language server suite (TypeScript/JS, Vue, HTML/CSS/JSON/ESLint, Pyright, YAML, Bash, Dockerfile, Tailwind, Svelte, Astro, GraphQL, Prisma, Emmet, Vim, PHP, plus `gopls`/`rust-analyzer`/`ruff` whenever `go`/`rustup`/`uv` are present). Pass `--without-lsp` / `-WithoutLsp` to skip, or run `omp-toolkit lsp-install --list` / `--only ts,vue,go,rust` anytime.

---

## CLI Examples

```sh
# Zero-embedding incremental Repo Map, symbol lookup, lexical IDF ranking, and references
omp-toolkit index map --root .
omp-toolkit index symbols --query "OmpMcpServer"
omp-toolkit index rank --query "ReadLedger unchanged diff"

# Multi-source smart reader (line selectors, hashline tags, JSON/SQLite/archives/PDF/.ipynb)
omp-toolkit read Cargo.toml --selector "1-20,-10"
omp-toolkit read package.json --json-query ".dependencies | keys"

# Cross-session project memory
omp-toolkit memory retain --title "Auth Flow" --content "JWT verified in src/auth.rs" --file src/auth.rs

# Fold a large source file to ~120 visible lines, or expand one full syntactic block
omp-toolkit summary src/code_ast.rs --unfold-until 120
omp-toolkit summary src/code_ast.rs --block-line 135

# Instant tree-sitter symbol outline
omp-toolkit outline src/mcp.rs --type function

# Repo-wide AST search (auto-detects languages, respects .gitignore)
omp-toolkit ast-grep --pattern 'oldCall($$$ARGS)' --include 'src/**/*.ts'

# Repo-wide AST rewrite preview (add --apply to write atomically)
omp-toolkit ast-edit --pattern 'oldCall($$$ARGS)' --rewrite 'newCall($$$ARGS)'

# Scan & resolve Git merge conflicts (preview diff by default; add --apply to write)
omp-toolkit conflicts scan
omp-toolkit conflicts resolve src/app.rs --index 1 --choice ours

# Check project LSP readiness & available DAP adapters
omp-toolkit lsp status
omp-toolkit debug-adapters

# Condense noisy build or failing test output
cargo test 2>&1 | omp-toolkit minimize --cmd "cargo test" --exit-code 101

# Run embedded Bash 5.3 shell with automatic output minimization
omp-toolkit shell "cargo test" --track-changes

# Run a Python or JS Code-Mode snippet with in-process omp.* helpers
omp-toolkit eval "len(omp.outline('src/mcp.rs')['items'])" --lang py

# Apply multi-file atomic text edits from JSON with inline verification
omp-toolkit batch-edit --file edits.json --verify "cargo check"

# Test the native Antigravity SessionStart workspace snapshot hook
printf '{"workspacePaths":["%s"]}' "$PWD" | omp-toolkit session-start
```

---

## Documentation

- [docs/clients.md](docs/clients.md) — Supported AI software, one-click setup, GUI `PATH` tips, and clean uninstall
- [docs/tools.md](docs/tools.md) — Complete MCP tool schemas and CLI reference
- [docs/architecture.md](docs/architecture.md) — Extraction philosophy, crate layout, and engineering decisions
- [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) — Upstream Oh My Pi (`v19.8.14`) and RTK MIT license attributions

## License

MIT — see [LICENSE](LICENSE).
