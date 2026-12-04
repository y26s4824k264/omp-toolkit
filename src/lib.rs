//! Full-power native extraction of Oh My Pi's highest-value engines:
//! - Zero-embedding incremental Tree-sitter repository index (`repo_index`)
//! - Multi-source selector reader with ReadLedger & hashline snapshots (`smart_read`, `read_ledger`)
//! - Tree-sitter structural reading & syntactic block expansion (`code_summary`, `code_outline`)
//! - Full-repository parallel AST search & rewrite (`ast_grep`, `ast_edit`)
//! - Atomic multi-file / multi-hunk + `omp-edit` multi-mode editing with auto-generated guard (`batch_edit`)
//! - Persistent cross-platform LSP connection pool & semantic rename (`lsp`)
//! - Embedded Bash 5.3 / Zsh 5.9 persistent & batch shell with auto-minimizer (`shell`)
//! - Persistent cross-platform Python/JS Code-Mode REPL with in-process `omp.*` bridge (`eval`)
//! - Cross-session SQLite FTS5 project & global memory with `blake3` staleness tracking (`memory`)
//! - Clean web page, feed & PDF URL reader powered by `omp-web` + `pdf-inspector` (`web_read`)
//! - Persistent cross-platform DAP debugger (`debug`)
//! - Standalone command output minimizer (`minimize_output`)
//! - Full-repository Git merge conflict scanner & structured resolver (`git_conflicts`)
//! - Native Antigravity `SessionStart` workspace snapshot hook (`session_start`)

pub mod batch_edit;
pub mod code_ast;
pub mod conflicts;
pub mod dap;
pub mod diff_util;
pub mod eval;
pub mod lsp;
pub mod mcp;
pub mod memory;
pub mod minimize;
pub mod output_budget;
pub mod path_guard;
pub mod read_ledger;
pub mod repo_index;
pub mod session_start;
pub mod setup;
pub mod shell;
pub mod smart_read;
pub mod web_read;
