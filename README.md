# OMP Toolkit

English · [简体中文](README.zh-CN.md)

A full-power, single-binary Rust extraction of [Oh My Pi](https://github.com/can1357/oh-my-pi) (`v19.4.3`)'s core engines — natively supporting **Windows**, **macOS**, and **Linux** (`x64` & `arm64`), and plugging cleanly into **Antigravity (AGY)**, **ChatGPT Desktop / Codex**, **WorkBuddy**, **CodeBuddy**, **Trae**, **Qoder**, **Tongyi Lingma**, **Claude Code**, **Cursor**, **VS Code / GitHub Copilot**, **Claude Desktop**, **Windsurf**, **Kiro**, **Cline**, **Roo Code**, **Zed**, and any stdio MCP client.

- **Cross-platform single native binary**: macOS (`arm64`/`x64`), Linux (`x64`/`arm64`), and Windows (`x64`/`arm64`) — embeds Oh My Pi's Bash 5.3 / Zsh 5.9 engine (`omp-shell`), 67+ cross-platform in-process coreutils (`omp-builtins`), AST/LSP/DAP engines, atomic `batch_edit`, native `SessionStart` workspace snapshot hook, and persistent Code-Mode `eval` bridge.
- **Automatic full language-server provisioning**: `install.sh` / `install.ps1` and `omp-toolkit lsp-install` automatically provision 18 mainstream language servers (TypeScript/JS, Vue 3, HTML/CSS/JSON/ESLint, Python Pyright + Ruff, YAML, Bash, Dockerfile, Tailwind CSS, Svelte, Astro, GraphQL, Prisma, Emmet, Vim, PHP, Go `gopls`, Rust `rust-analyzer`) into an isolated managed directory (pass `--without-lsp` to skip).
- **In-process MCP & CLI with universal spill protection**: zero `/tmp` patch leaks, universal `<=8.5 KB` serialized MCP response budgeting with disk spill across all 11 tools, and AST destructive-command safety guards.
- **Non-intrusive setup**: never edits your global `CLAUDE.md`, `AGENTS.md`, or `GEMINI.md`; structural rewrites and conflict resolutions default to dry-run unified diff preview (`apply: false`).
- **Built-in one-click setup & rollback**: `omp-toolkit setup` configures or cleanly removes integrations across 17 supported international & Chinese AI clients.

---

## Core Capabilities (11 MCP Tools)

| Tool | Read / Write | What it extracts from Oh My Pi (`v19.4.3`) |
| --- | --- | --- |
| `code_summary` | Read-only | Tree-sitter AST-folded reading with progressive BFS unfolding (`unfold_until_lines`) **and** syntactic block expansion (`block_line`, including Rust `#[...]`/`///` doc comments, JS/TS/Java/C++ doc comments, Vue SFC blocks, and decorators). |
| `code_outline` | Read-only | Instant tree-sitter symbol map (functions, structs, classes, interfaces, methods & exact line ranges) with zero LSP startup cost. |
| `ast_grep` | Read-only | Full-repository parallel AST search (`omp-ast` + `omp-xfs`) with `.gitignore`/worktree awareness, globs, automatic per-file language detection, multi-pattern captures, and pagination. |
| `ast_edit` | Dry-run default | Full-repository parallel AST structural rewrites with mandatory post-rewrite tree-sitter syntax checks. Previews unified diff (`apply: false`) or writes atomically (`apply: true`). |
| `batch_edit` | Atomic multi-file | Atomic multi-file / multi-hunk literal text edits (`create` XOR `hunks`, CRLF preservation, `±50`-line unique drift auto-recovery, `dry_run`, `best_effort`, unified `diff`) with optional post-edit `verify` via embedded `omp-shell` + auto-minimizer. |
| `lsp` | Persistent pool | Cross-platform warm LSP pool (auto-syncs external edits made by your host agent, indexing-progress awareness, security toggles `OMP_LSP_DISABLE_PROJECT_CONFIG`/`OMP_LSP_DISABLE_LOCAL_BINARIES`, auto-reaps idle servers). Supports `status`, `diagnostics`, `definition`, `references`, `hover`, `type_definition`, `implementation`, `symbols`, `workspace_symbols`, `code_actions`, `rename`, `rename_file`, `reload`, and `shutdown`. |
| `shell` | Persistent + Batch | Full-power embedded Bash 5.3 / Zsh 5.9 engine (`omp-shell` + `omp-builtins`: in-process `rg`, `fd`, `jq`, `sed`, `grep`, `awk`, `find`, `diff`, `perl`) with persistent `cwd`/env sessions, concurrent batch `commands` mode, automatic `omp-shell::minimizer` compression, `<=8.5 KB` inline cap with disk spill, AST destructive-command guard (`analyze_approval`), and optional Git change tracking. |
| `eval` | Persistent Code Mode | Persistent cross-platform Python 3 and JavaScript (Bun/Node) REPL whose variables survive across turns, wired to an authenticated loopback `omp.*` bridge (`outline`, `summary`, `ast_grep`, `ast_edit`, `batch_edit`, `lsp`, `shell`, `read`, `minimize`, `git_conflicts`) for single-turn multi-step code analysis & verification. |
| `debug` | Persistent sessions | Cross-platform multi-session DAP debugger using OMP's 14-adapter `defaults.json` (both stdio & TCP socket adapters like `dlv`/`codelldb`). Supports `launch`, `attach`, conditional breakpoints, stepping, `threads`, `stack_trace`, `scopes`, `variables`, `evaluate`, `output`, and `terminate`. |
| `minimize_output` | Read-only | Command-aware output minimizer powered by `omp-shell::minimizer` (20+ Rust filters + 67 TOML pipelines for `cargo`, `git`, `pytest`, `jest`, `tsc`, `go`, `docker`, `gradle`, etc.). |
| `git_conflicts` | Dry-run default | Parallel full-repo scan for 2-way & diff3 3-way Git conflict markers, plus structured batch resolution (`ours`, `theirs`, `base`, `both`, `both_reverse`, `delete`, or `custom`), CRLF-safe, diff preview by default. |

---

## Supported AI Coding Software (17 Targets)

| Software | One-Click Command | Integration Method |
| --- | --- | --- |
| **Google Antigravity (AGY)** | `./install.sh --client antigravity` | Self-sufficient native toggleable plugin at `~/.gemini/config/plugins/omp-toolkit/` (`plugin.json` + 8-tool eager `mcp_config.json` + native `SessionStart` `hooks.json` + `rules/AGENTS.md` + `SKILL.md`) |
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
- [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) — Upstream Oh My Pi (`v19.4.3`) and RTK MIT license attributions

## License

MIT — see [LICENSE](LICENSE).
