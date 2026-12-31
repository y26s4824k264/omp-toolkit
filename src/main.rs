use std::{
    io::{self, Read},
    path::PathBuf,
    sync::Arc,
};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use omp_toolkit::{
    batch_edit::{self, BatchEditInput, FileEditSpec},
    code_ast::{self, AstEditInput, AstGrepInput, OutlineInput, RewriteRule, SummaryInput},
    conflicts::{self, ConflictsInput},
    dap::{self, DebugInput, session::DapManager},
    eval::{self, EvalInput, EvalPool},
    lsp::{self, LspInput, pool::LspPool},
    mcp,
    memory::{self, MemoryInput},
    minimize::{self, MinimizeInput},
    repo_index::{self, RepoIndexInput},
    session_start,
    setup::{self, Client, SetupOptions},
    shell::{self, ShellInput, ShellPool},
    smart_read::{self, SmartReadInput},
};

#[derive(Parser)]
#[command(
    name = "omp-toolkit",
    version,
    about = "Full-power native MCP server & CLI extracting Oh My Pi's core engines (AST, Repo Index, Smart Read + ReadLedger, Multi-mode Edit, LSP, DAP, embedded Bash 5.3 shell, persistent Code-Mode eval, Memory, conflicts, output minimizer)"
)]
struct Cli {
    /// Project root directory (defaults to current working directory).
    #[arg(long, global = true)]
    root: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Start the persistent stdio MCP server (recommended for coding agents).
    Mcp,
    /// Fold a source file into an AST-aware structural summary, or expand a single syntactic block.
    Summary {
        file: PathBuf,
        #[arg(long)]
        lang: Option<String>,
        /// Expand the full syntactic block at this 1-based line (including attributes/decorators).
        #[arg(long)]
        block_line: Option<u32>,
        #[arg(long)]
        unfold_until: Option<u32>,
        #[arg(long)]
        unfold_limit: Option<u32>,
        #[arg(long)]
        json: bool,
    },
    /// List top-level symbols and members of a source file using tree-sitter.
    Outline {
        file: PathBuf,
        #[arg(long)]
        lang: Option<String>,
        #[arg(long = "type")]
        types: Vec<String>,
        #[arg(long)]
        include_imports: bool,
    },
    /// Full-repository parallel AST structural search.
    AstGrep {
        /// AST pattern(s) to match.
        #[arg(long = "pattern", required = true)]
        patterns: Vec<String>,
        /// Optional subdirectory or file inside `--root`.
        #[arg(long)]
        path: Option<PathBuf>,
        #[arg(long)]
        lang: Option<String>,
        #[arg(long)]
        selector: Option<String>,
        #[arg(long)]
        include: Option<String>,
        #[arg(long = "exclude")]
        exclude: Vec<String>,
        #[arg(long)]
        strictness: Option<String>,
        #[arg(long)]
        hidden: bool,
        #[arg(long, default_value_t = 0)]
        offset: usize,
        #[arg(long, default_value_t = 30)]
        limit: usize,
    },
    /// Full-repository parallel AST structural rewrite (preview diff by default; pass `--apply` to write).
    AstEdit {
        #[arg(long)]
        pattern: String,
        #[arg(long)]
        rewrite: String,
        #[arg(long)]
        path: Option<PathBuf>,
        #[arg(long)]
        lang: Option<String>,
        #[arg(long)]
        selector: Option<String>,
        #[arg(long)]
        include: Option<String>,
        #[arg(long = "exclude")]
        exclude: Vec<String>,
        #[arg(long)]
        strictness: Option<String>,
        #[arg(long)]
        skip_overlaps: bool,
        #[arg(long)]
        apply: bool,
    },
    /// Atomic multi-file / multi-hunk or `omp-edit` multi-mode editing from a file or stdin (`-`).
    BatchEdit {
        /// Path to JSON/patch payload file, or `-` for stdin.
        #[arg(long, default_value = "-")]
        file: String,
        /// Edit mode: `hunks` (default), `hashline`, `replace`, `patch`, `apply_patch`, or `sloppy`.
        #[arg(long)]
        mode: Option<String>,
        /// Allow editing auto-generated files (`*.pb.go`, `DO NOT EDIT`, etc.).
        #[arg(long)]
        allow_generated: bool,
        /// Validate and preview diffs without modifying disk.
        #[arg(long)]
        dry_run: bool,
        /// Write valid files and report per-file errors instead of all-or-nothing rollback.
        #[arg(long)]
        best_effort: bool,
        /// Include unified diffs in output.
        #[arg(long)]
        diff: bool,
        /// Optional shell verification command to execute after successful writes.
        #[arg(long)]
        verify: Option<String>,
        /// Verification timeout in seconds (default: 60).
        #[arg(long)]
        verify_timeout: Option<u64>,
    },
    /// Zero-embedding incremental Tree-sitter repository index (`search`, `map`, `symbols`, `rank`, `references`, `blast_radius`, `refresh`, `status`, `clear`).
    Index {
        /// Action: `search`, `map`, `symbols`, `rank`, `references`, `blast_radius`, `refresh`, `status`, or `clear`.
        action: String,
        #[arg(long)]
        path: Option<PathBuf>,
        #[arg(long)]
        query: Option<String>,
        #[arg(long = "keyword")]
        keywords: Vec<String>,
        #[arg(long)]
        kind: Option<String>,
        #[arg(long = "lang")]
        languages: Vec<String>,
        #[arg(long)]
        exported_only: bool,
        #[arg(long = "focus-file")]
        focus_files: Vec<String>,
        #[arg(long)]
        focus_query: Option<String>,
        #[arg(long)]
        no_refresh: bool,
        #[arg(long)]
        limit: Option<usize>,
        #[arg(long)]
        max_bytes: Option<usize>,
    },
    /// Multi-source smart reader (line selectors, hashline tags, JSON/JSONL `jaq`, SQLite, archives, PDF, `.ipynb`).
    Read {
        /// File inside `--root` (omit only when `--ledger-action` is set).
        file: Option<PathBuf>,
        /// Multi-range / tail line selector (e.g. `1-40,120-160,-20`).
        #[arg(long)]
        selector: Option<String>,
        #[arg(long)]
        start_line: Option<usize>,
        #[arg(long)]
        end_line: Option<usize>,
        /// Disable `[path#TAG]` hashline header output.
        #[arg(long)]
        no_hashline: bool,
        /// In-process `jq` query for JSON/JSONL files.
        #[arg(long)]
        json_query: Option<String>,
        /// Read-only SQL query for `.sqlite`/`.db` files.
        #[arg(long)]
        sqlite_query: Option<String>,
        /// Member path inside a `.zip`/`.tar`/`.tar.gz` archive.
        #[arg(long)]
        archive_member: Option<String>,
        /// 1-based page selector for `.pdf` files (e.g. `1-3,7`).
        #[arg(long)]
        pages: Option<String>,
        #[arg(long)]
        limit: Option<usize>,
        #[arg(long)]
        force: bool,
        #[arg(long)]
        ledger_action: Option<String>,
        /// Disable automatic secret/private-key/`.env` redaction.
        #[arg(long)]
        no_redact: bool,
    },
    /// Cross-session SQLite FTS5 project & global knowledge memory (`retain`, `recall`, `list`, `edit`, `forget`, `stats`, `audit`, `prune`, `export`).
    Memory {
        action: String,
        #[arg(long)]
        scope: Option<String>,
        #[arg(long)]
        id: Option<i64>,
        /// Comma-separated or repeated memory IDs for `prune`.
        #[arg(long = "ids", value_delimiter = ',')]
        ids: Vec<i64>,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        content: Option<String>,
        #[arg(long)]
        kind: Option<String>,
        #[arg(long = "tag-add")]
        tags: Vec<String>,
        #[arg(long)]
        tag: Option<String>,
        #[arg(long = "file")]
        files: Vec<String>,
        #[arg(long)]
        importance: Option<f64>,
        #[arg(long)]
        query: Option<String>,
        #[arg(long)]
        limit: Option<usize>,
        /// Apply deletions in `prune` (defaults to dry-run preview).
        #[arg(long)]
        apply: bool,
        /// Age threshold in days for `audit` / `prune`.
        #[arg(long)]
        older_than_days: Option<u64>,
        /// Include memories whose tracked files are all missing on disk (`prune`).
        #[arg(long)]
        prune_missing: bool,
        /// Include memories with stale files (`prune`).
        #[arg(long)]
        prune_stale: bool,
    },
    /// Run a single LSP action (for warm reuse across turns, use `omp-toolkit mcp`).
    Lsp {
        action: String,
        file: Option<PathBuf>,
        #[arg(long)]
        line: Option<u32>,
        #[arg(long)]
        column: Option<u32>,
        #[arg(long)]
        symbol: Option<String>,
        #[arg(long)]
        query: Option<String>,
        #[arg(long)]
        new_name: Option<String>,
        #[arg(long)]
        apply: bool,
        #[arg(long)]
        timeout: Option<u64>,
    },
    /// Auto-install and verify the managed language server suite (TypeScript, Vue, Web/ESLint,
    /// Python/Pyright, YAML, Bash, Docker, Tailwind, Svelte, Astro, GraphQL, Prisma, PHP, Go, Rust, Ruff).
    LspInstall {
        /// Optional comma-separated or repeated targets (e.g. `--only ts,vue,go,rust`); omit for the full suite.
        #[arg(long = "only")]
        only: Vec<String>,
        /// List installation status of all managed language servers without installing anything.
        #[arg(long)]
        list: bool,
        /// Preview install actions without running package managers or modifying disk.
        #[arg(long)]
        dry_run: bool,
        /// Reinstall/upgrade servers even if already found on PATH.
        #[arg(long)]
        force: bool,
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Run a command in the embedded Bash 5.3 / Zsh 5.9 engine with automatic OMP output minimization.
    Shell {
        /// Command line to execute.
        command: String,
        #[arg(long)]
        cwd: Option<PathBuf>,
        #[arg(long, default_value_t = 60)]
        timeout: u64,
        /// Disable automatic output minimization.
        #[arg(long)]
        no_minimize: bool,
        /// Allow destructive commands blocked by the AST safety guard.
        #[arg(long)]
        allow_destructive: bool,
        /// Report Git changed files before vs. after execution.
        #[arg(long)]
        track_changes: bool,
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Execute a Python or JavaScript Code-Mode snippet with in-process `omp.*` helpers.
    Eval {
        /// Code cell to execute.
        code: String,
        /// Kernel language: `py` (default) or `js`.
        #[arg(long, default_value = "py")]
        lang: String,
        #[arg(long, default_value_t = 30)]
        timeout: u64,
        /// Report Git changed files before vs. after execution.
        #[arg(long)]
        track_changes: bool,
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Inspect available DAP debug adapters (live multi-step sessions run over `omp-toolkit mcp`).
    DebugAdapters,
    /// Compress noisy CLI output from stdin or a file using OMP's command-aware minimizer.
    Minimize {
        /// Original command line (e.g. "cargo test", "git diff", "pytest").
        #[arg(long = "cmd")]
        command: String,
        #[arg(long, default_value_t = 0)]
        exit_code: i32,
        /// Optional log file inside `--root`; reads stdin when omitted.
        #[arg(long)]
        file: Option<PathBuf>,
        #[arg(long, default_value_t = 0)]
        min_chars: usize,
        #[arg(long)]
        json: bool,
    },
    /// Scan or resolve Git merge conflicts across a file or repository.
    Conflicts {
        /// `scan` or `resolve`.
        action: String,
        /// Optional file or subdirectory inside `--root` (required file for `resolve`).
        file: Option<PathBuf>,
        /// Optional include glob when scanning.
        #[arg(long)]
        include: Option<String>,
        /// Optional exclude glob(s) when scanning.
        #[arg(long = "exclude")]
        exclude: Vec<String>,
        /// 1-based conflict index to resolve.
        #[arg(long)]
        index: Option<usize>,
        /// Apply `--choice` to all conflict blocks in `file`.
        #[arg(long)]
        all: bool,
        /// Resolution strategy: ours | theirs | base | both | both_reverse | delete | custom.
        #[arg(long)]
        choice: Option<String>,
        /// Replacement text when `--choice custom` (supports @ours/@theirs/@base/@both lines).
        #[arg(long)]
        custom_text: Option<String>,
        /// Write resolved file atomically (defaults to unified diff preview).
        #[arg(long)]
        apply: bool,
    },
    /// List supported built-in AST languages.
    Languages,
    /// Native Antigravity `SessionStart` hook emitting a compact <=2400B workspace snapshot JSON.
    SessionStart,
    /// Native Antigravity `PreInvocation` hook auto-recalling prompt-relevant memories once per prompt.
    PreInvocation,
    /// Native Antigravity `Stop` hook for zero-token turn-end experience consolidation (always returns `{}`).
    PostTurn,
    /// Detect, configure, preview, or remove integrations for supported AI coding clients.
    Setup {
        /// Client(s) to configure: `auto`, `list`, `antigravity`, `antigravity-mcp`,
        /// `claude-code`, `codex`, `cursor`, `vscode`, `claude-desktop`, `windsurf`, `zed`,
        /// `workbuddy`, `codebuddy`, `trae`, `qoder`, `lingma`, `kiro`, `cline`, `roo-code`.
        #[arg(long = "client", default_value = "list")]
        clients: Vec<String>,
        /// Print ready-to-paste config snippet for one client without modifying disk.
        #[arg(long)]
        print: Option<String>,
        /// Copy this binary into a stable bin directory (e.g. ~/.local/bin) before registering.
        #[arg(long)]
        install_bin: Option<PathBuf>,
        /// Remove the `omp` integration from the selected client(s).
        #[arg(long)]
        remove: bool,
        /// Preview actions without modifying any files or invoking external CLIs.
        #[arg(long)]
        dry_run: bool,
        /// Replace an existing `omp` entry even if it points to another binary.
        #[arg(long)]
        force: bool,
        /// Omit embedding current PATH into GUI MCP config `env.PATH`.
        #[arg(long)]
        no_path_env: bool,
        /// Override home directory (advanced / testing).
        #[arg(long, hide = true)]
        home: Option<PathBuf>,
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
}

fn main() -> Result<()> {
    let handle = std::thread::Builder::new()
        .name("omp-main".into())
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .thread_stack_size(8 * 1024 * 1024)
                .build()
                .context("initialize tokio runtime")?;
            let res = rt.block_on(async_main());
            rt.shutdown_timeout(std::time::Duration::from_millis(150));
            res
        })
        .context("spawn 16 MiB main thread")?;
    match handle.join() {
        Ok(res) => res,
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

async fn async_main() -> Result<()> {
    let cli = Cli::parse();
    if matches!(cli.command, Command::SessionStart) {
        let resp = session_start::run_hook(cli.root).await;
        println!("{}", serde_json::to_string(&resp).unwrap_or_else(|_| "{}".into()));
        return Ok(());
    }
    if matches!(cli.command, Command::PreInvocation) {
        let resp = session_start::run_pre_invocation_hook(cli.root).await;
        println!("{}", serde_json::to_string(&resp).unwrap_or_else(|_| "{}".into()));
        return Ok(());
    }
    if matches!(cli.command, Command::PostTurn) {
        let resp = session_start::run_post_turn_hook(cli.root).await;
        println!("{}", serde_json::to_string(&resp).unwrap_or_else(|_| "{}".into()));
        return Ok(());
    }

    let root = match cli.root {
        Some(r) => r,
        None => std::env::current_dir().context("resolve current directory")?,
    };

    match cli.command {
        Command::SessionStart | Command::PreInvocation | Command::PostTurn => unreachable!(),
        Command::Mcp => mcp::serve_stdio().await,
        Command::Languages => {
            println!("{}", code_ast::supported_languages());
            Ok(())
        }
        Command::Setup {
            clients,
            print,
            install_bin,
            remove,
            dry_run,
            force,
            no_path_env,
            home,
            json,
        } => {
            let exe_path = std::env::current_exe().context("resolve current executable")?;
            let current_exe = omp_toolkit::path_guard::canonicalize_clean(&exe_path)
                .unwrap_or(exe_path);
            let binary = match install_bin {
                Some(dir) => setup::install_binary(&current_exe, &dir, dry_run)?,
                None => current_exe,
            };
            let opts = SetupOptions {
                binary,
                home: home.clone(),
                path_env: None,
                dry_run,
                force,
                include_path_env: !no_path_env,
            };

            if let Some(target) = print {
                let c = Client::parse(&target)?;
                println!("{}", setup::render_snippet(c, &opts)?);
                return Ok(());
            }

            if clients.len() == 1 && clients[0].eq_ignore_ascii_case("list") {
                let detected = setup::detect_clients(home.as_deref())?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&detected)?);
                } else {
                    println!("{:<18} {:<10} TARGET", "CLIENT", "DETECTED");
                    for row in detected {
                        println!(
                            "{:<18} {:<10} {}",
                            row.client,
                            if row.detected { "yes" } else { "no" },
                            row.target
                        );
                    }
                    println!("\nRun `omp-toolkit setup --client auto --dry-run` to preview, or `--client antigravity` to configure one.");
                }
                return Ok(());
            }

            let mut resolved = Vec::new();
            for raw in &clients {
                if raw.eq_ignore_ascii_case("auto") {
                    for c in setup::resolve_auto_clients(home.as_deref())? {
                        if !resolved.contains(&c) {
                            resolved.push(c);
                        }
                    }
                } else {
                    let c = Client::parse(raw)?;
                    if !resolved.contains(&c) {
                        resolved.push(c);
                    }
                }
            }

            if resolved.is_empty() {
                if json {
                    println!("[]");
                } else {
                    println!("No supported clients auto-detected. Specify `--client <name>` or `--print <name>` (see `omp-toolkit setup --client list`).");
                }
                return Ok(());
            }

            let reports = if remove {
                setup::remove_clients(&resolved, &opts)?
            } else {
                setup::apply_clients(&resolved, &opts)?
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&reports)?);
            } else {
                for r in reports {
                    println!("[{}] {} -> {}\n    {}", r.status, r.display_name, r.target, r.message);
                }
            }
            Ok(())
        }
        Command::Summary {
            file,
            lang,
            block_line,
            unfold_until,
            unfold_limit,
            json,
        } => {
            let out = code_ast::code_summary(SummaryInput {
                root,
                file,
                lang,
                block_line,
                unfold_until_lines: unfold_until,
                unfold_limit_lines: unfold_limit,
                min_body_lines: None,
                min_comment_lines: None,
                compact: Some(!json),
                force: None,
                diff_only: None,
                hashline: None,
            })?;
            print!("{out}");
            Ok(())
        }
        Command::Conflicts {
            action,
            file,
            include,
            exclude,
            index,
            all,
            choice,
            custom_text,
            apply,
        } => {
            let val = conflicts::execute(ConflictsInput {
                action,
                root,
                file,
                include,
                exclude: (!exclude.is_empty()).then_some(exclude),
                hidden: None,
                max_conflicts: None,
                index,
                all: Some(all),
                choice,
                custom_text,
                resolutions: None,
                apply: Some(apply),
            })
            .await?;
            println!("{}", serde_json::to_string_pretty(&val)?);
            Ok(())
        }
        Command::Outline {
            file,
            lang,
            types,
            include_imports,
        } => {
            let val = code_ast::code_outline(OutlineInput {
                root,
                file,
                lang,
                types: (!types.is_empty()).then_some(types),
                include_imports: Some(include_imports),
                force: None,
            })?;
            println!("{}", serde_json::to_string_pretty(&val)?);
            Ok(())
        }
        Command::AstGrep {
            patterns,
            path,
            lang,
            selector,
            include,
            exclude,
            strictness,
            hidden,
            offset,
            limit,
        } => {
            let val = code_ast::ast_grep(AstGrepInput {
                root,
                path,
                patterns,
                lang,
                selector,
                include,
                exclude: (!exclude.is_empty()).then_some(exclude),
                strictness,
                hidden: Some(hidden),
                offset: Some(offset),
                limit: Some(limit),
            })
            .await?;
            println!("{}", serde_json::to_string_pretty(&val)?);
            Ok(())
        }
        Command::AstEdit {
            pattern,
            rewrite,
            path,
            lang,
            selector,
            include,
            exclude,
            strictness,
            skip_overlaps,
            apply,
        } => {
            let val = code_ast::ast_edit(AstEditInput {
                root,
                path,
                rules: vec![RewriteRule { pattern, rewrite }],
                lang,
                selector,
                include,
                exclude: (!exclude.is_empty()).then_some(exclude),
                strictness,
                skip_overlaps: Some(skip_overlaps),
                max_replacements: None,
                max_files: None,
                apply: Some(apply),
                diagnostics: None,
            })
            .await?;
            println!("{}", serde_json::to_string_pretty(&val)?);
            Ok(())
        }
        Command::BatchEdit {
            file,
            mode,
            allow_generated,
            dry_run,
            best_effort,
            diff,
            verify,
            verify_timeout,
        } => {
            let raw = if file == "-" {
                let mut buf = String::new();
                io::stdin()
                    .read_to_string(&mut buf)
                    .context("read batch-edit payload from stdin")?;
                buf
            } else {
                std::fs::read_to_string(&file)
                    .with_context(|| format!("read batch-edit payload file {file}"))?
            };
            let is_omp_mode = mode
                .as_deref()
                .is_some_and(|m| !m.trim().is_empty() && !m.eq_ignore_ascii_case("hunks"));
            let (edits, payload) = if is_omp_mode {
                (Vec::new(), Some(raw))
            } else {
                let parsed: Vec<FileEditSpec> =
                    serde_json::from_str(&raw).context("parse batch-edit JSON array")?;
                (parsed, None)
            };
            let pool = ShellPool::new();
            let res = batch_edit::execute(
                &pool,
                BatchEditInput {
                    root,
                    mode,
                    payload,
                    edits,
                    allow_generated: Some(allow_generated),
                    dry_run: Some(dry_run),
                    best_effort: Some(best_effort),
                    diff: if diff { Some(true) } else { None },
                    verify,
                    verify_timeout_sec: verify_timeout,
                    diagnostics: None,
                },
            )
            .await;
            pool.shutdown_all().await;
            let val = res?;
            println!("{}", serde_json::to_string_pretty(&val)?);
            Ok(())
        }
        Command::Index {
            action,
            path,
            query,
            keywords,
            kind,
            languages,
            exported_only,
            focus_files,
            focus_query,
            no_refresh,
            limit,
            max_bytes,
        } => {
            let val = repo_index::execute(RepoIndexInput {
                root,
                action,
                path,
                query,
                keywords: (!keywords.is_empty()).then_some(keywords),
                kind,
                languages: (!languages.is_empty()).then_some(languages),
                exported_only: Some(exported_only),
                focus_files: (!focus_files.is_empty()).then_some(focus_files),
                focus_query,
                refresh: Some(!no_refresh),
                limit,
                max_bytes,
            })?;
            println!("{}", serde_json::to_string_pretty(&val)?);
            Ok(())
        }
        Command::Read {
            file,
            selector,
            start_line,
            end_line,
            no_hashline,
            json_query,
            sqlite_query,
            archive_member,
            pages,
            limit,
            force,
            ledger_action,
            no_redact,
        } => {
            let out = smart_read::execute(
                SmartReadInput {
                    root,
                    file,
                    selector,
                    start_line,
                    end_line,
                    hashline: Some(!no_hashline),
                    json_query,
                    sqlite_query,
                    archive_member,
                    pages,
                    limit,
                    force: Some(force),
                    diff_only: None,
                    ledger_action,
                    redact_secrets: Some(!no_redact),
                },
                None,
                None,
            )?;
            print!("{out}");
            Ok(())
        }
        Command::Memory {
            action,
            scope,
            id,
            ids,
            title,
            content,
            kind,
            tags,
            tag,
            files,
            importance,
            query,
            limit,
            apply,
            older_than_days,
            prune_missing,
            prune_stale,
        } => {
            let is_export = action.trim().eq_ignore_ascii_case("export");
            let val = memory::execute(MemoryInput {
                action,
                root: Some(root),
                scope,
                id,
                title,
                content,
                kind,
                tags: (!tags.is_empty()).then_some(tags),
                tag,
                files: (!files.is_empty()).then_some(files),
                importance,
                query,
                limit,
                apply: Some(apply),
                ids: (!ids.is_empty()).then_some(ids),
                older_than_days,
                prune_missing: prune_missing.then_some(true),
                prune_stale: prune_stale.then_some(true),
            })?;
            if is_export && let Some(md) = val["markdown"].as_str() {
                print!("{md}");
            } else {
                println!("{}", serde_json::to_string_pretty(&val)?);
            }
            Ok(())
        }
        Command::Lsp {
            action,
            file,
            line,
            column,
            symbol,
            query,
            new_name,
            apply,
            timeout,
        } => {
            let pool = LspPool::new();
            let res = lsp::execute(
                &pool,
                LspInput {
                    action,
                    root,
                    file,
                    files: None,
                    line,
                    column,
                    symbol,
                    query,
                    new_name,
                    apply: Some(apply),
                    timeout_sec: timeout,
                },
            )
            .await;
            pool.shutdown_all().await;
            let val = res?;
            println!("{}", serde_json::to_string_pretty(&val)?);
            Ok(())
        }
        Command::LspInstall {
            only,
            list,
            dry_run,
            force,
            json,
        } => {
            if list {
                let statuses = lsp::install::list_status(None);
                if json {
                    println!("{}", serde_json::to_string_pretty(&statuses)?);
                } else {
                    println!("{:<16} {:<10} {:<10} LANGUAGES / BINARY", "SERVER", "STATUS", "VIA");
                    for s in statuses {
                        let detail = s
                            .resolved_binary
                            .unwrap_or_else(|| format!("({})", s.languages));
                        println!(
                            "{:<16} {:<10} {:<10} {}",
                            s.id,
                            if s.available { "ready" } else { "missing" },
                            s.installer,
                            detail
                        );
                    }
                }
                return Ok(());
            }
            let summary = lsp::install::install_servers(&lsp::install::InstallOptions {
                only,
                dry_run,
                force,
                managed_dir: None,
            })?;
            if json {
                println!("{}", serde_json::to_string_pretty(&summary)?);
            } else {
                println!("Managed LSP directory: {}", summary.managed_dir);
                for step in &summary.steps {
                    println!("[{}] {} ({})\n    {}", step.status, step.group, step.installer, step.message);
                }
                let ready = summary.statuses.iter().filter(|s| s.available).count();
                println!(
                    "\nLanguage servers ready: {ready}/{} (run `omp-toolkit lsp-install --list` for details)",
                    summary.statuses.len()
                );
            }
            Ok(())
        }
        Command::Shell {
            command,
            cwd,
            timeout,
            no_minimize,
            allow_destructive,
            track_changes,
            json,
        } => {
            let pool = ShellPool::new();
            let res = shell::execute(
                &pool,
                ShellInput {
                    action: None,
                    root,
                    command: Some(command),
                    commands: None,
                    session_id: Some("cli".into()),
                    cwd,
                    env: None,
                    timeout_sec: Some(timeout),
                    minimize: Some(!no_minimize),
                    max_bytes: None,
                    allow_destructive: Some(allow_destructive),
                    track_changes: Some(track_changes),
                },
            )
            .await;
            pool.shutdown_all().await;
            let val = res?;
            if json {
                println!("{}", serde_json::to_string_pretty(&val)?);
            } else if let Some(out) = val["output"].as_str() {
                print!("{out}");
                if !out.ends_with('\n') && !out.is_empty() {
                    println!();
                }
            }
            Ok(())
        }
        Command::Eval {
            code,
            lang,
            timeout,
            track_changes,
            json,
        } => {
            let lsp_pool = Arc::new(LspPool::new());
            let shell_pool = Arc::new(ShellPool::new());
            let eval_pool = EvalPool::new(Arc::clone(&lsp_pool), Arc::clone(&shell_pool));
            let res = eval::execute(
                &eval_pool,
                EvalInput {
                    action: None,
                    root,
                    lang: Some(lang),
                    code: Some(code),
                    session_id: Some("cli".into()),
                    timeout_sec: Some(timeout),
                    max_bytes: None,
                    track_changes: Some(track_changes),
                },
            )
            .await;
            eval_pool.shutdown_all().await;
            shell_pool.shutdown_all().await;
            lsp_pool.shutdown_all().await;
            let val = res?;
            if json {
                println!("{}", serde_json::to_string_pretty(&val)?);
            } else if let Some(out) = val["output"].as_str() {
                print!("{out}");
                if !out.ends_with('\n') && !out.is_empty() {
                    println!();
                }
            }
            Ok(())
        }
        Command::DebugAdapters => {
            let mgr = DapManager::new();
            let val = dap::execute(
                &mgr,
                DebugInput {
                    action: "adapters".into(),
                    root: Some(root),
                    session_id: None,
                    program: None,
                    args: None,
                    adapter: None,
                    stop_on_entry: None,
                    pid: None,
                    host: None,
                    port: None,
                    file: None,
                    line: None,
                    condition: None,
                    hit_condition: None,
                    levels: None,
                    frame_id: None,
                    variable_ref: None,
                    expression: None,
                    context: None,
                    clear: None,
                    timeout_sec: None,
                },
            )
            .await?;
            println!("{}", serde_json::to_string_pretty(&val)?);
            Ok(())
        }
        Command::Minimize {
            command,
            exit_code,
            file,
            min_chars,
            json,
        } => {
            let input = if let Some(f) = file {
                MinimizeInput {
                    command,
                    exit_code: Some(exit_code),
                    output: None,
                    root: Some(root),
                    file: Some(f),
                    min_chars: Some(min_chars),
                }
            } else {
                let mut raw = String::new();
                io::stdin()
                    .read_to_string(&mut raw)
                    .context("read stdin for minimize")?;
                MinimizeInput {
                    command,
                    exit_code: Some(exit_code),
                    output: Some(raw),
                    root: None,
                    file: None,
                    min_chars: Some(min_chars),
                }
            };
            let val = minimize::minimize_output(input)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&val)?);
            } else if let Some(text) = val.get("text").and_then(|v| v.as_str()) {
                print!("{text}");
            }
            Ok(())
        }
    }
}
