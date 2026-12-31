# Third-party notices

The toolkit's MCP server, CLI, LSP/DAP/Shell/Eval engines, and glue code are licensed under the root [MIT License](LICENSE). Third-party components extracted from upstream projects retain their respective licenses:

| Included material | Upstream source | License |
| --- | --- | --- |
| `crates/ast`, `crates/builtins`, `crates/diff`, `crates/edit`, `crates/iso`, `crates/shell`, `crates/vcs`, `crates/vfs`, `crates/xfs` | [Oh My Pi](https://github.com/can1357/oh-my-pi) (`v19.8.14`, `b5d5c07`, selectively synced through `b22a5ea`: `crates/edit` through `9b000b9` PR `#25153`, `crates/shell` through `018df64` PRs `#24844`/`#24846`/`#25155`/`#25154`, `crates/builtins` `perl` & `direnv` through `e20ca87` PR `#24972`, `crates/vfs` through `b417d79` PR `#24793`, plus LSP partial-name hint PR `#25156`; `crates/ast` also includes local Vue SFC native support and explicit-lang/Go search enhancements; `crates/shell/src/minimizer` includes RTK-adapted filters) | MIT ([LICENSE](LICENSE), [crates/ast/LICENSE](crates/ast/LICENSE), [crates/builtins/LICENSE](crates/builtins/LICENSE), [crates/shell/NOTICE](crates/shell/NOTICE)) |
| `pdf-inspector`, `rusqlite` (bundled SQLite + FTS5) | crates.io dependencies (`pdf-inspector` MIT/Apache-2.0, SQLite Public Domain) | MIT / Apache-2.0 / Public Domain |
| `assets/lsp-defaults.json`, `assets/dap-defaults.json` | [Oh My Pi](https://github.com/can1357/oh-my-pi) (`packages/coding-agent/src`) | MIT |
| `crates/vendor/grep-searcher` | `grep-searcher` 0.1.17 via Oh My Pi vendor tree | MIT / Unlicense ([LICENSE-MIT](crates/vendor/grep-searcher/LICENSE-MIT), [UNLICENSE](crates/vendor/grep-searcher/UNLICENSE)) |
| `crates/vendor/jaq-core`, `jaq-json`, `jaq-std` | `jaq` 3.1.2 / 2.0.3 / 3.0.4 via Oh My Pi vendor tree | MIT |
| `crates/vendor/tree-sitter-go` | `tree-sitter-go` 0.25.0 via Oh My Pi vendor tree | MIT ([LICENSE](crates/vendor/tree-sitter-go/LICENSE)) |
| `crates/ast/src/language/testdata/ini.wasm` | `tree-sitter-ini` 1.4.0 test fixture | Apache-2.0 ([licenses/tree-sitter-ini-1.4.0-APACHE-2.0.txt](licenses/tree-sitter-ini-1.4.0-APACHE-2.0.txt)) |
