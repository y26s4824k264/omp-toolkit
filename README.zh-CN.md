# OMP Toolkit

[English](README.md) · 简体中文

从 [Oh My Pi (OMP)](https://github.com/can1357/oh-my-pi) (`v19.8.14`) 完整抽取的**纯 Rust 单二进制**全功能代码智能与执行引擎，原生支持 **Windows / macOS / Linux**（`x64` & `arm64`），一键适配 **Antigravity（反重力）**、**ChatGPT 桌面端 / Codex**、**WorkBuddy**、**CodeBuddy**、**Trae / Trae CN**、**Qoder**、**通义灵码**、**Claude Code**、**Cursor**、**VS Code / GitHub Copilot**、**Claude Desktop**、**Windsurf**、**Kiro**、**Cline**、**Roo Code**、**Zed** 及任意 stdio MCP 客户端。

- **跨平台纯 Rust 单二进制全栈内核**：完整支持 macOS（`arm64`/`x64`）、Linux（`x64`/`arm64`）、Windows（`x64`/`arm64`）——内置 Oh My Pi 嵌入式 Bash 5.3 / Zsh 5.9 引擎（`omp-shell`）、67+ 进程内 coreutils（`omp-builtins`）、AST/LSP/DAP/`omp-edit` 引擎、零 Embedding 增量索引（`repo_index`）、会话级防重读账本（`ReadLedger`）、多源智能读取（`smart_read`）、跨会话项目记忆（`memory`）、原生 `SessionStart` 启动快照 Hook，以及持久 Python/JS Code-Mode `eval` 回环桥。
- **默认自动补齐最全语言服务器**：`install.sh` / `install.ps1` 与 `omp-toolkit lsp-install` 会自动把 18 套主流语言服务器（TypeScript/JS、Vue 3、HTML/CSS/JSON/ESLint、Python Pyright + Ruff、YAML、Bash、Dockerfile、Tailwind CSS、Svelte、Astro、GraphQL、Prisma、Emmet、Vim、PHP、Go `gopls`、Rust `rust-analyzer`）安装到独立托管目录并自动发现，不污染全局环境（传 `--without-lsp` 可跳过）。
- **全工具统一 `<=8.5 KB` 溢盘保护与安全护栏**：MCP 与 CLI 进程内直调、零 `/tmp` 临时 patch 泄漏；所有 14 个 MCP 工具的最终序列化响应均自动受 `<=8.5 KB` 内联预算保护（超限时保持合法 JSON 并将完整输出落盘给出 `spill_path`）；`shell` 内置 AST 级破坏性命令拦截（`analyze_approval`）。
- **对宿主 AI 零干扰、零污染**：绝不修改全局 `CLAUDE.md`、`AGENTS.md` 或 `GEMINI.md`；结构化改写与冲突解决默认只读预览 unified diff（`apply: false`）。
- **内置跨平台一键适配与卸载**：`omp-toolkit setup` 支持 17 种国内外主流客户端的自动检测、演练预览（`--dry-run`）、一键接入和无痕卸载（`--remove`）。

---

## 核心能力（14 个高杠杆 MCP 工具）

| MCP 工具 | 读写模式 | 抽取自 OMP (`v19.8.14`) 及 v2.2 扩展核心能力 |
| --- | --- | --- |
| `repo_index` | 只读（外部缓存） | **零 Embedding 增量 Tree-sitter 仓库索引**（SQLite+FTS5 缓存于仓库外，`mtime`+`blake3` 毫秒级跳过）：一站式多路 RRF **混合检索**（`search`，融合 AST 语法块 BM25F + 中文 CJK Bigram + 符号 + 零等待热态 LSP + 零字节静默共改先验）、Personalized PageRank **架构 Repo Map**（`map`）、跨仓符号秒查（`symbols`）、AST 块 **BM25F 文件与片段排序**（`rank`）、免 LSP 静态跨文件引用（`references`）与确定性变更影响面分析（**`blast_radius`**，含非符号契约/CI/Schema 风险与共改文件推荐）。 |
| `smart_read` | 只读 | **多源智能读取 + 会话 ReadLedger 防重读/增量 Diff** + 自动敏感凭证/私钥/`.env` 脱敏（`redact_secrets`）+ 文件级 pitfall 提醒 + `[path#TAG]` 哈希锚点：支持多段/尾部行选择器（`1-40,120-160,-20`）、进程内 `jaq` JSON/JSONL 切片、只读 SQLite 表结构/`SELECT`、`.zip`/`.tar`/`.tar.gz` 成员缓存读取、原生 `pdf-inspector` PDF 转 Markdown 与 `.ipynb` 单元格投影。 |
| `code_summary` | 只读 | Tree-sitter AST 智能折叠阅读（`unfold_until_lines`）+ **精准语法块展开（`block_line`）**，接入会话 **ReadLedger**（防重复吐代码）与可选 `hashline: true` 锚点。 |
| `code_outline` | 只读 | Tree-sitter 毫秒级符号大纲，无需等待 LSP 启动，接入会话 **ReadLedger**。 |
| `ast_grep` | 只读 | 全仓并行 AST 结构搜索（`omp-ast` + `omp-xfs`），自动遵守 `.gitignore`/worktree exclude、自动推断语言、多 pattern、元变量捕获与分页。 |
| `ast_edit` | 默认预览 | 全仓并行 AST 结构化改写，改写后强制 tree-sitter 语法校验；默认 `apply: false` 返回 diff，`apply: true` 原子写盘。 |
| `batch_edit` | 多文件原子编辑 | 支持默认 `hunks` 模式及上游 `omp-edit` 5 模式（`hashline`/`apply_patch`/`patch`/`replace`/`sloppy` + 持久 `@register` 剪贴板）、默认开启自动生成文件守卫（`allow_generated`）、文件级 `memory_hints` 自动预警、`.ipynb` 透明编辑、CRLF 保留、`±50` 行漂移恢复及内联 `verify`。 |
| `lsp` | 常驻连接池 | 跨平台常驻 LSP 连接池（自动同步磁盘改写、`$/progress` 感知、安全开关、空闲自动休眠），内置 55 种服务器配置，支持 14 项语义操作。 |
| `shell` | 持久 + 并发批跑 | 满血嵌入式 Bash 5.3 / Zsh 5.9 引擎（`omp-shell` + `omp-builtins`），支持持久会话、单次并发最多 12 条 `commands`、自动输出压缩、`<=8.5 KB` 溢盘、AST 危险命令拦截、Git 变更追踪与零 Token 报错指纹 `experience_hint` 自动纠偏。 |
| `eval` | 持久 Code Mode | 跨平台持久 Python 3 / JavaScript (Bun/Node) REPL，通过鉴权回环桥暴露 `ROOT` 与全部 `omp.*`（含 `repo_index`、`smart_read`、`memory`）。 |
| `memory` | SQLite FTS5 | 跨会话项目与全局知识记忆库（借鉴 `mnemopi`）：支持 `camelCase`/词干/中文分词召回、重要度 × 时效 × BM25 排序、基于 `blake3` 的 **`stale_files` 过期检测与 `SessionStart` 过期降权**、零 Token 自发经验沉淀（`experience_signals` 两次规则晋升、`co_edit_edges`、ROI 跟踪），以及 **`audit` 体检（含 `low_roi`）**、默认预览的 **`prune` 批量清理** 与 Markdown **`export` 导出**。 |
| `debug` | 常驻多会话 | 跨平台常驻多会话 DAP 调试器，内置 OMP 14 种适配器配置（stdio & TCP socket）。 |
| `minimize_output` | 只读 | 基于 `omp-shell::minimizer` 的命令输出压缩器（20+ Rust 过滤器 + 67 条 TOML 管道）。 |
| `git_conflicts` | 默认预览 | 并行扫描全仓 2-way 与 diff3 3-way Git 冲突标记并结构化解决，保留 CRLF，默认 diff 预览。 |

---

## 支持的 AI 编程软件一览（17 种目标）

| 软件 | 一键适配命令 | 适配方式与写入位置 |
| --- | --- | --- |
| **Google Antigravity（反重力）** | `./install.sh --client antigravity` | 生成自包含、可一键开关的原生插件包 `~/.gemini/config/plugins/omp-toolkit/`（`plugin.json` + 7 个核心高频工具 `eager` / 8 个按需 `lazy` 的 `mcp_config.json` + 原生 `SessionStart` 启动快照、`PreInvocation` 自动记忆召回与零 Token `Stop`（`post-turn`）`hooks.json` + 自主记忆/LSP 与 `>150k` 缓存卫生规则 `rules/AGENTS.md` + `SKILL.md`） |
| **Antigravity（仅全局 MCP）** | `./install.sh --client antigravity-mcp` | 原子合并到 `~/.gemini/config/mcp_config.json` |
| **腾讯 WorkBuddy** | `./install.sh --client workbuddy` | 原子合并到 `~/.workbuddy-ai/mcp.json`（或共用 `~/.codebuddy/.mcp.json`，带 `type: stdio`）；也可用 `--print workbuddy` 粘贴到桌面端「连接器 → 自定义连接器」 |
| **腾讯 CodeBuddy（CLI / IDE）** | `./install.sh --client codebuddy` | 原子合并到 `~/.codebuddy/.mcp.json`（`mcpServers.omp`，带 `type: stdio`） |
| **字节跳动 Trae / Trae CN** | `./install.sh --client trae` | 原子合并到 `~/.trae/mcp.json`（Trae CN 独立目录时写入 `~/.trae-cn/mcp.json`） |
| **阿里云 Qoder** | `./install.sh --client qoder` | 原子合并 `mcpServers.omp` 到 `~/.qoder/settings.json`（严格保留其他配置项） |
| **阿里云通义灵码** | `omp-toolkit setup --print lingma` | 输出标准 `mcpServers` JSON 供 IDE 侧边栏「个人设置 → MCP 服务 → 手动添加」粘贴 |
| **Claude Code** | `./install.sh --client claude-code` | 调用 `claude mcp add --scope user --transport stdio omp -- <bin> mcp`（不改 `CLAUDE.md`） |
| **ChatGPT 桌面端 / Codex** | `./install.sh --client codex`（或 `chatgpt`） | 保留注释原子更新 `~/.codex/config.toml` 的 `[mcp_servers.omp]`（不改 `AGENTS.md`，无 `codex` CLI 也能生效） |
| **Cursor** | `./install.sh --client cursor` | 原子合并到 `~/.cursor/mcp.json`（`mcpServers.omp`） |
| **VS Code / GitHub Copilot** | `./install.sh --client vscode` | 原子合并到用户级 `Code/User/mcp.json`（`servers.omp`） |
| **Claude Desktop** | `./install.sh --client claude-desktop` | 原子合并到 `claude_desktop_config.json`（`mcpServers.omp`） |
| **Windsurf** | `./install.sh --client windsurf` | 原子合并到 `~/.codeium/windsurf/mcp_config.json`（`mcpServers.omp`） |
| **AWS Kiro** | `./install.sh --client kiro` | 原子合并到 `~/.kiro/settings/mcp.json`（`mcpServers.omp`） |
| **Cline（VS Code 扩展）** | `./install.sh --client cline` | 原子合并到 `globalStorage/saoudrizwan.claude-dev/settings/cline_mcp_settings.json` |
| **Roo Code（VS Code 扩展）** | `./install.sh --client roo-code` | 原子合并到 `globalStorage/rooveterinaryinc.roo-cline/settings/mcp_settings.json` |
| **Zed** | `omp-toolkit setup --print zed` | 输出 `context_servers.omp` JSON 片段供粘贴到 JSONC 设置中 |

> 完整配置路径、macOS/Linux GUI 应用 `PATH` 继承处理与冲突保护细节见 [docs/clients.md](docs/clients.md)。

---

## 快速上手

构建需要 Rust 工具链（[rust-toolchain.toml](rust-toolchain.toml) 指定的 nightly 版本用于上游 `xutf` 的 `portable_simd`）。

### 1. 仅编译并安装二进制（不动任何 AI 软件配置）

```sh
./install.sh
# 单一可执行文件安装到 ~/.local/bin/omp-toolkit
```

### 2. 检测本机已安装的 AI 软件并演练预览（只读不写盘）

```sh
omp-toolkit setup --client list
omp-toolkit setup --client auto --dry-run
```

### 3. 一键编译、安装并适配

```sh
# macOS / Linux
./install.sh --client antigravity                                       # 仅适配反重力（推荐原生插件）
./install.sh --client antigravity --client claude-code --client cursor  # 同时适配多个客户端
./install.sh --client auto                                              # 自动适配所有已检测到的客户端
```

```powershell
# Windows PowerShell
.\install.ps1 -Client antigravity
.\install.ps1 -Client auto -DryRun
```

### 4. 一键无痕卸载（保留其他 MCP 配置）

```sh
omp-toolkit setup --client antigravity --remove
omp-toolkit setup --client cursor --remove
```

`install.sh` 和 `install.ps1` 默认会自动执行 `omp-toolkit lsp-install`，把上述 18 套主流语言服务器一次性补齐到独立托管目录（macOS/Linux：`~/.local/share/omp-toolkit/lsp`，Windows：`%LOCALAPPDATA%\OMP Toolkit\lsp`；原生生态 `gopls`/`rust-analyzer`/`ruff` 在检测到对应工具链时自动补齐）。如暂不需要可传 `--without-lsp` / `-WithoutLsp`，也可随时运行 `omp-toolkit lsp-install --list` 或 `--only ts,vue,go,rust` 单独查看与补齐。

---

## CLI 常用示例

```sh
# 零 Embedding 增量 Repo Map、跨仓符号查询与词法 IDF 文件排序
omp-toolkit index map --root .
omp-toolkit index symbols --query "OmpMcpServer"
omp-toolkit index rank --query "ReadLedger unchanged diff"

# 多源智能读取（多段/尾部选择器、hashline 锚点、JSON/SQLite/压缩包/PDF/.ipynb）
omp-toolkit read Cargo.toml --selector "1-20,-10"
omp-toolkit read package.json --json-query ".dependencies | keys"

# 跨会话项目记忆
omp-toolkit memory retain --title "鉴权链路" --content "JWT 校验入口位于 src/auth.rs" --file src/auth.rs

# 智能折叠阅读大文件（按 ~120 行预算渐进展开）或精准展开单个完整语法块
omp-toolkit summary src/code_ast.rs --unfold-until 120
omp-toolkit summary src/code_ast.rs --block-line 135

# 快速提取文件符号大纲
omp-toolkit outline src/mcp.rs --type function

# 全仓并行 AST 搜索（自动推断语言并遵守 .gitignore）
omp-toolkit ast-grep --pattern 'oldCall($$$ARGS)' --include 'src/**/*.ts'

# 全仓并行 AST 改写预览（确认后加 --apply 原子写盘）
omp-toolkit ast-edit --pattern 'oldCall($$$ARGS)' --rewrite 'newCall($$$ARGS)'

# 多文件原子文本编辑（可附带内联校验命令）
omp-toolkit batch-edit --file edits.json --verify "cargo check"

# 全仓扫描与结构化解决 Git 合并冲突（默认预览 diff，加 --apply 写盘）
omp-toolkit conflicts scan
omp-toolkit conflicts resolve src/app.rs --index 1 --choice ours

# 嵌入式 Bash 5.3 Shell（自动压缩输出 + 可选 Git 变更追踪）
omp-toolkit shell "cargo test" --track-changes

# Python / JS Code-Mode 脚本（直接调用进程内 omp.* 引擎）
omp-toolkit eval "len(omp.outline('src/mcp.rs')['items'])" --lang py

# 查看当前项目匹配的 LSP 服务器与本机 DAP 适配器
omp-toolkit lsp status
omp-toolkit debug-adapters

# 压缩冗长构建或失败测试输出
cargo test 2>&1 | omp-toolkit minimize --cmd "cargo test" --exit-code 101

# 测试原生 Antigravity SessionStart 工作区快照 Hook
printf '{"workspacePaths":["%s"]}' "$PWD" | omp-toolkit session-start
```

---

## 项目文档导航

- [docs/clients.md](docs/clients.md) — 17 种国内外 AI 软件支持矩阵、一键适配/卸载与 GUI `PATH` 避坑指南
- [docs/tools.md](docs/tools.md) — 14 个 MCP 工具参数手册与完整 CLI 参考
- [docs/architecture.md](docs/architecture.md) — 抽取架构、全栈引擎布局与核心工程设计
- [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) — 上游 Oh My Pi (`v19.8.14`) 与 RTK 开源归属声明

## 许可证

MIT — 详见 [LICENSE](LICENSE)。
