//! Persistent LSP facade exposing IDE-grade code intelligence over MCP and CLI.

pub mod client;
pub mod config;
pub mod edit;
pub mod install;
pub mod pool;

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use rmcp::schemars::{self, JsonSchema};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::timeout as tokio_timeout;

use crate::{
    lsp::{
        client::LspClient,
        config::{
            ResolvedServer, ServerDef, has_project_marker, is_vue_file, load_definitions,
            load_idle_timeout, resolve_vue_ts_companion, select_servers, server_status,
        },
        edit::{FileMove, apply_or_preview_workspace_edits, collect_workspace_edits},
        pool::LspPool,
    },
    path_guard::{
        display_relative, file_uri_to_path, path_to_file_uri, resolve_file_in_root,
        resolve_lsp_position, resolve_new_path_in_root, resolve_root,
    },
};

#[derive(Debug, Deserialize, JsonSchema)]
pub struct LspInput {
    /// `status`, `diagnostics`, `definition`, `references`, `hover`, `type_definition`, `implementation`, `symbols`, `workspace_symbols`, `code_actions`, `rename`, `rename_file`, `reload`, `shutdown`.
    pub action: String,
    /// Absolute project root.
    pub root: PathBuf,
    /// Relative target file.
    pub file: Option<PathBuf>,
    /// Extra files for batch `diagnostics`.
    pub files: Option<Vec<PathBuf>>,
    /// 1-based line.
    pub line: Option<u32>,
    /// 1-based column.
    pub column: Option<u32>,
    /// Symbol name (`name` or `name#N`) to auto-locate position.
    pub symbol: Option<String>,
    /// Query for `workspace_symbols`.
    pub query: Option<String>,
    /// New name (`rename`) or path (`rename_file`).
    pub new_name: Option<String>,
    /// `rename`/`rename_file`: false previews diff; true applies.
    pub apply: Option<bool>,
    /// Timeout seconds (5..=120, default: 25).
    pub timeout_sec: Option<u64>,
}

/// Execute an LSP action against the persistent connection pool.
pub async fn execute(pool: &LspPool, input: LspInput) -> Result<Value> {
    let action = input.action.trim().to_ascii_lowercase();
    if action == "shutdown" {
        pool.shutdown_all().await;
        return Ok(json!({ "status": "shutdown_complete" }));
    }

    let root = resolve_root(&input.root)?;
    let timeout = Duration::from_secs(input.timeout_sec.unwrap_or(25).clamp(5, 120));
    let defs = load_definitions(&root)?;
    let idle_timeout = load_idle_timeout(&root)?;

    match action.as_str() {
        "reload" => {
            let restarted = pool.reload_root(&root).await;
            Ok(json!({
                "status": "reloaded",
                "root": root,
                "restarted_servers": restarted,
            }))
        }
        "status" => {
            let active: Vec<Value> = pool
                .active_servers()
                .await
                .into_iter()
                .map(|info| {
                    json!({
                        "name": info.name,
                        "workspace_root": info.workspace_root,
                        "idle_secs": info.idle_secs,
                        "idle_timeout_ms": info.idle_timeout_ms.unwrap_or(0),
                        "indexing": info.indexing,
                        "active_progress": info.active_progress,
                    })
                })
                .collect();
            let servers = server_status(&defs, &root);
            let available_matching: Vec<&Value> = servers
                .iter()
                .filter(|s| s["available"] == true && s["matches_root"] == true)
                .collect();
            let installed_servers: Vec<&str> = servers
                .iter()
                .filter(|s| s["available"] == true)
                .filter_map(|s| s["name"].as_str())
                .collect();
            Ok(json!({
                "root": root,
                "idle_timeout_ms": idle_timeout.map(|d| d.as_millis() as u64).unwrap_or(0),
                "active_connections": active,
                "ready_for_project": available_matching,
                "installed_servers": installed_servers,
                "managed_lsp_dir": install::managed_lsp_root().map(|p| p.display().to_string()),
                "total_catalog_servers": servers.len(),
                "hint": "Run `omp-toolkit lsp-install` to auto-provision missing language servers (TypeScript, Vue, HTML/CSS/JSON/ESLint, Python, YAML, Bash, Docker, Tailwind, Svelte, Astro, GraphQL, Prisma, PHP, Go, Rust, Ruff).",
            }))
        }
        "diagnostics" => {
            let mut targets = Vec::new();
            if let Some(f) = input.file {
                targets.push(resolve_file_in_root(&root, &f)?);
            }
            if let Some(list) = input.files {
                for f in list {
                    let abs = resolve_file_in_root(&root, &f)?;
                    if !targets.contains(&abs) {
                        targets.push(abs);
                    }
                }
            }
            ensure!(
                !targets.is_empty(),
                "diagnostics requires `file` or `files`"
            );
            let batch_deadline =
                Instant::now() + timeout.clamp(Duration::from_secs(5), Duration::from_secs(120));
            let per_file_cap =
                (MAX_DIAGNOSTICS_BATCH_TOTAL / targets.len().max(1)).clamp(5, MAX_DIAGNOSTICS_PER_FILE);
            let mut reports = Vec::with_capacity(targets.len());
            for abs in targets {
                let display = display_relative(&root, &abs);
                let Some(rem) = batch_deadline.checked_duration_since(Instant::now()) else {
                    reports.push(json!({
                        "file": display,
                        "status": "budget_exhausted",
                        "diagnostics": [],
                        "note": "Shared LSP diagnostics batch deadline reached; re-run on remaining files.",
                    }));
                    continue;
                };
                if rem < Duration::from_secs(1) {
                    reports.push(json!({
                        "file": display,
                        "status": "budget_exhausted",
                        "diagnostics": [],
                        "note": "Shared LSP diagnostics batch deadline reached; re-run on remaining files.",
                    }));
                    continue;
                }
                let file_timeout = timeout.min(rem);
                let candidates = select_servers(&defs, &root, Some(&abs), "diagnostics");
                if candidates.is_empty() {
                    reports.push(json!({
                        "file": display,
                        "status": "no_server",
                        "diagnostics": [],
                    }));
                    continue;
                }
                let mut selected = Vec::new();
                if is_vue_file(&abs) {
                    selected.extend(candidates.iter().filter(|s| !s.def.is_linter));
                } else if let Some(p) = candidates.iter().find(|s| !s.def.is_linter) {
                    selected.push(p);
                }
                selected.extend(candidates.iter().filter(|s| s.def.is_linter));

                let mut all_diags = Vec::new();
                let mut servers_used = Vec::new();
                let mut indexing_servers = Vec::new();
                let mut errors = Vec::new();
                for srv in selected {
                    let Some(srv_rem) = batch_deadline.checked_duration_since(Instant::now()) else {
                        errors.push(format!("{}: batch deadline reached", srv.def.name));
                        break;
                    };
                    let step_timeout = file_timeout.min(srv_rem);
                    match get_or_start_server(pool, &defs, &root, srv, step_timeout, idle_timeout)
                        .await
                    {
                        Ok(client) => {
                            let _ = client.reconcile_open_files().await;
                            let finished_index = client
                                .wait_for_index(step_timeout.min(Duration::from_secs(5)))
                                .await;
                            if !finished_index || !client.active_progress_tokens().await.is_empty() {
                                indexing_servers.push(srv.def.name.clone());
                            }
                            let diag_budget = batch_deadline
                                .checked_duration_since(Instant::now())
                                .unwrap_or(Duration::from_millis(200))
                                .min(step_timeout);
                            match client.diagnostics(&abs, diag_budget).await {
                                Ok(items) => {
                                    servers_used.push(srv.def.name.clone());
                                    for item in items {
                                        all_diags.push(format_diagnostic(&srv.def.name, &item));
                                    }
                                }
                                Err(e) => errors.push(format!("{}: {e:#}", srv.def.name)),
                            }
                        }
                        Err(e) => errors.push(format!("{}: {e:#}", srv.def.name)),
                    }
                }
                let indexing_in_progress = !indexing_servers.is_empty();
                let (capped_diags, total_count, error_count, warning_count) =
                    prioritize_and_cap_diagnostics(all_diags, per_file_cap);
                let mut report = json!({
                    "file": display,
                    "servers": servers_used,
                    "error_count": error_count,
                    "diagnostics": capped_diags,
                    "indexing_in_progress": indexing_in_progress,
                    "server_errors": errors,
                });
                if warning_count > 0 {
                    report["warning_count"] = json!(warning_count);
                }
                if total_count > per_file_cap {
                    let omitted = total_count - per_file_cap;
                    report["total_diagnostics"] = json!(total_count);
                    report["omitted_count"] = json!(omitted);
                    report["truncation_note"] = json!(format!(
                        "Showing top {per_file_cap} diagnostics (errors prioritized; {omitted} lower-priority items omitted)."
                    ));
                }
                if indexing_in_progress {
                    report["indexing_servers"] = json!(indexing_servers);
                    report["note"] = json!("Language server is still indexing; diagnostics may be incomplete until indexing completes (check `lsp` action `status`).");
                }
                reports.push(report);
            }
            Ok(json!({ "reports": reports }))
        }
        "workspace_symbols" => {
            let query = input
                .query
                .as_deref()
                .map(str::trim)
                .filter(|q| !q.is_empty())
                .context("workspace_symbols requires `query`")?;
            let candidates = select_servers(&defs, &root, None, "workspace_symbols");
            ensure!(
                !candidates.is_empty(),
                "no available language server matches this workspace root"
            );
            let mut results = Vec::new();
            let mut servers = Vec::new();
            let mut failures = Vec::new();
            for srv in candidates {
                match pool.get_or_start(&srv, timeout, idle_timeout).await {
                    Ok(client) => {
                        if !client.supports("workspaceSymbolProvider", "workspace/symbol").await {
                            continue;
                        }
                        client.wait_for_index(timeout.min(Duration::from_secs(10))).await;
                        match client
                            .request("workspace/symbol", json!({ "query": query }), timeout)
                            .await
                        {
                            Ok(Value::Array(items)) => {
                                servers.push(srv.def.name.clone());
                                for item in items.into_iter().take(100) {
                                    results.push(simplify_location_item(&root, item));
                                }
                            }
                            Ok(_) => servers.push(srv.def.name.clone()),
                            Err(e) => failures.push(format!("{}: {e:#}", srv.def.name)),
                        }
                    }
                    Err(e) => failures.push(format!("{}: {e:#}", srv.def.name)),
                }
            }
            Ok(json!({
                "query": query,
                "servers": servers,
                "count": results.len(),
                "symbols": results,
                "failures": failures,
            }))
        }
        "definition" | "references" | "hover" | "type_definition" | "implementation"
        | "symbols" | "code_actions" => {
            let file = input
                .file
                .as_ref()
                .with_context(|| format!("{action} requires `file`"))?;
            let abs = resolve_file_in_root(&root, file)?;
            let display = display_relative(&root, &abs);
            let candidates = select_servers(&defs, &root, Some(&abs), &action);
            ensure!(
                !candidates.is_empty(),
                "no installed language server handles {display}"
            );
            let (cap_key, method) = match action.as_str() {
                "definition" => ("definitionProvider", "textDocument/definition"),
                "references" => ("referencesProvider", "textDocument/references"),
                "hover" => ("hoverProvider", "textDocument/hover"),
                "type_definition" => ("typeDefinitionProvider", "textDocument/typeDefinition"),
                "implementation" => ("implementationProvider", "textDocument/implementation"),
                "symbols" => ("documentSymbolProvider", "textDocument/documentSymbol"),
                "code_actions" => ("codeActionProvider", "textDocument/codeAction"),
                _ => unreachable!(),
            };

            let mut failures = Vec::new();
            let mut empty_fallback: Option<Value> = None;
            for srv in candidates {
                let client =
                    match get_or_start_server(pool, &defs, &root, &srv, timeout, idle_timeout).await
                    {
                    Ok(c) => c,
                    Err(e) => {
                        failures.push(format!("{}: {e:#}", srv.def.name));
                        continue;
                    }
                };
                if !client.supports(cap_key, method).await {
                    continue;
                }
                let _ = client.reconcile_open_files().await;
                let doc = client.sync_file(&abs).await?;
                if matches!(action.as_str(), "references" | "definition" | "implementation") {
                    client.wait_for_index(timeout.min(Duration::from_secs(10))).await;
                }
                let params = match action.as_str() {
                    "symbols" => json!({ "textDocument": { "uri": doc.uri } }),
                    "code_actions" => {
                        let (l, c) = resolve_lsp_position(
                            &doc.text,
                            input.line,
                            input.column,
                            input.symbol.as_deref(),
                        )?;
                        let line_diags = client
                            .diagnostics_for_line(
                                &abs,
                                &doc.uri,
                                l,
                                timeout.min(Duration::from_millis(600)),
                            )
                            .await;
                        json!({
                            "textDocument": { "uri": doc.uri },
                            "range": {
                                "start": { "line": l, "character": c },
                                "end": { "line": l, "character": c },
                            },
                            "context": { "diagnostics": line_diags },
                        })
                    }
                    _ => {
                        let (l, c) = resolve_lsp_position(
                            &doc.text,
                            input.line,
                            input.column,
                            input.symbol.as_deref(),
                        )?;
                        let mut p = json!({
                            "textDocument": { "uri": doc.uri },
                            "position": { "line": l, "character": c },
                        });
                        if action == "references" {
                            p["context"] = json!({ "includeDeclaration": true });
                        }
                        p
                    }
                };

                match client.request(method, params, timeout).await {
                    Ok(val) => {
                        let formatted = match action.as_str() {
                            "definition" | "references" | "type_definition" | "implementation" => {
                                simplify_locations(&root, val)
                            }
                            _ => val,
                        };
                        let mut payload = json!({
                            "file": display,
                            "server": srv.def.name,
                            "result": formatted,
                        });
                        if !is_empty_lsp_result(&payload["result"]) {
                            return Ok(payload);
                        }
                        if empty_fallback.is_none() {
                            if matches!(
                                action.as_str(),
                                "references" | "definition" | "implementation" | "type_definition"
                            ) && !client.active_progress_tokens().await.is_empty()
                            {
                                payload["note"] = json!(format!(
                                    "{} is still indexing; results may be incomplete",
                                    srv.def.name
                                ));
                            } else if srv.def.name == "rust-analyzer"
                                && client
                                    .lacks_rust_crate(&doc.uri, timeout.min(Duration::from_secs(2)))
                                    .await
                            {
                                payload["note"] = json!(
                                    "rust-analyzer loaded no crate that contains this file, so it cannot resolve its symbols; check `cargo metadata` in its checkout and whether a `mod` declares the file"
                                );
                            }
                            empty_fallback = Some(payload);
                        }
                    }
                    Err(e) => failures.push(format!("{}: {e:#}", srv.def.name)),
                }
            }
            if let Some(fallback) = empty_fallback {
                return Ok(fallback);
            }
            bail!(
                "no language server completed `{action}` for {display}: {}",
                failures.join("; ")
            );
        }
        "rename" => {
            let file = input.file.as_ref().context("rename requires `file`")?;
            let new_name = input
                .new_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .context("rename requires `new_name`")?;
            let abs = resolve_file_in_root(&root, file)?;
            let display = display_relative(&root, &abs);
            let candidates = select_servers(&defs, &root, Some(&abs), "rename");
            ensure!(
                !candidates.is_empty(),
                "no installed language server handles {display}"
            );
            let mut failures = Vec::new();
            for srv in candidates {
                let client =
                    match get_or_start_server(pool, &defs, &root, &srv, timeout, idle_timeout).await
                    {
                    Ok(c) => c,
                    Err(e) => {
                        failures.push(format!("{}: {e:#}", srv.def.name));
                        continue;
                    }
                };
                if !client.supports("renameProvider", "textDocument/rename").await {
                    continue;
                }
                let _ = client.reconcile_open_files().await;
                let doc = client.sync_file(&abs).await?;
                let (l, c) = resolve_lsp_position(
                    &doc.text,
                    input.line,
                    input.column,
                    input.symbol.as_deref(),
                )?;
                client.wait_for_index(timeout.min(Duration::from_secs(10))).await;
                // Ranges for files the server has not opened come from its background index,
                // which may predate external edits. Open any unopened edit targets from disk and
                // re-request rename until all touched files are computed against disk text (#23553).
                let mut last_by_uri = None;
                let mut rename_err = None;
                for _attempt in 0..4 {
                    match client
                        .request(
                            "textDocument/rename",
                            json!({
                                "textDocument": { "uri": doc.uri },
                                "position": { "line": l, "character": c },
                                "newName": new_name,
                            }),
                            timeout,
                        )
                        .await
                    {
                        Ok(edit_val) => {
                            let by_uri = collect_workspace_edits(&[edit_val])?;
                            let uris: Vec<String> = by_uri.keys().cloned().collect();
                            last_by_uri = Some(by_uri);
                            if uris.is_empty() || !client.open_unopened_uris(&uris).await {
                                break;
                            }
                        }
                        Err(e) => {
                            rename_err = Some(e);
                            break;
                        }
                    }
                }
                if let Some(e) = rename_err {
                    failures.push(format!("{}: {e:#}", srv.def.name));
                    continue;
                }
                if let Some(by_uri) = last_by_uri {
                    let apply = input.apply.unwrap_or(false);
                    let mut res = apply_or_preview_workspace_edits(&root, by_uri, None, apply)?;
                    res["server"] = json!(srv.def.name);
                    if apply {
                        let _ = client.reconcile_open_files().await;
                    }
                    return Ok(res);
                }
            }
            bail!(
                "no language server supports rename for {display}: {}",
                failures.join("; ")
            );
        }
        "rename_file" => {
            let file = input.file.as_ref().context("rename_file requires `file`")?;
            let raw_dest = input
                .new_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .context("rename_file requires `new_name` (sibling filename or relative path)")?;
            let from_abs = resolve_file_in_root(&root, file)?;
            let from_display = display_relative(&root, &from_abs);
            let dest_input = if !raw_dest.contains('/') && !raw_dest.contains('\\') {
                from_abs
                    .parent()
                    .unwrap_or(&root)
                    .join(raw_dest)
            } else {
                PathBuf::from(raw_dest)
            };
            let to_abs = resolve_new_path_in_root(&root, &dest_input)?;
            let to_display = display_relative(&root, &to_abs);
            ensure!(
                std::fs::symlink_metadata(&to_abs).is_err(),
                "destination already exists: {to_display}"
            );

            let old_uri = path_to_file_uri(&from_abs)?;
            let new_uri = path_to_file_uri(&to_abs)?;
            let candidates = select_servers(&defs, &root, Some(&from_abs), "rename_file");
            let mut ws_edits = Vec::new();
            let mut servers_used = Vec::new();
            let mut clients_used = Vec::new();

            for srv in candidates {
                let Ok(client) =
                    get_or_start_server(pool, &defs, &root, &srv, timeout, idle_timeout).await
                else {
                    continue;
                };
                if !client.supports_will_rename_files().await {
                    continue;
                }
                let _ = client.reconcile_open_files().await;
                let _ = client.sync_file(&from_abs).await;
                client.wait_for_index(timeout.min(Duration::from_secs(10))).await;
                if let Ok(edit_val) = client
                    .request(
                        "workspace/willRenameFiles",
                        json!({ "files": [{ "oldUri": old_uri, "newUri": new_uri }] }),
                        timeout,
                    )
                    .await
                {
                    servers_used.push(srv.def.name.clone());
                    ws_edits.push(edit_val);
                    clients_used.push(client);
                }
            }

            let by_uri = collect_workspace_edits(&ws_edits)?;
            let apply = input.apply.unwrap_or(false);
            let mut res = apply_or_preview_workspace_edits(
                &root,
                by_uri,
                Some(FileMove {
                    from_abs: from_abs.clone(),
                    to_abs: to_abs.clone(),
                    from_display,
                    to_display,
                }),
                apply,
            )?;
            res["servers"] = json!(servers_used);
            if apply {
                pool.close_path_for_all(&from_abs).await;
                for client in clients_used {
                    client.close_uri(&old_uri).await;
                    let _ = client
                        .notify(
                            "workspace/didRenameFiles",
                            json!({ "files": [{ "oldUri": old_uri, "newUri": new_uri }] }),
                        )
                        .await;
                    let _ = client.reconcile_open_files().await;
                }
            }
            Ok(res)
        }
        other => bail!(
            "unknown lsp action '{other}'; expected status, diagnostics, definition, references, hover, type_definition, implementation, symbols, workspace_symbols, code_actions, rename, rename_file, reload, or shutdown"
        ),
    }
}

fn is_empty_lsp_result(val: &Value) -> bool {
    match val {
        Value::Null => true,
        Value::Array(items) => items.is_empty(),
        _ => false,
    }
}

async fn get_or_start_server(
    pool: &LspPool,
    defs: &[ServerDef],
    root: &Path,
    srv: &ResolvedServer,
    timeout: Duration,
    idle_timeout: Option<Duration>,
) -> Result<std::sync::Arc<LspClient>> {
    if srv.def.name == "vue-language-server" {
        let bridge = match resolve_vue_ts_companion(defs, root, &srv.workspace_root) {
            Some(companion) => pool
                .get_or_start(&companion, timeout, idle_timeout)
                .await
                .ok(),
            None => None,
        };
        return pool
            .get_or_start_with_bridge(srv, timeout, idle_timeout, bridge)
            .await;
    }
    pool.get_or_start(srv, timeout, idle_timeout).await
}

#[derive(Debug, Clone)]
pub struct WarmLspSymbol {
    pub rel_path: String,
    pub name: String,
    pub container: Option<String>,
    pub kind: Option<u64>,
    pub start_line: u32,
    pub end_line: u32,
    pub server: String,
}

/// Query already-warm language servers for `workspace/symbol` with a strict sub-second budget
/// (e.g. 250ms). Returns empty immediately (`0ms`) when no language server is warm for `root`.
pub async fn query_warm_workspace_symbols(
    pool: &LspPool,
    root: &Path,
    query: &str,
    budget: Duration,
) -> (Vec<WarmLspSymbol>, Vec<String>) {
    if auto_lsp_disabled() || budget.is_zero() {
        return (Vec::new(), Vec::new());
    }
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let Ok(canon_root) = resolve_root(root) else {
        return (Vec::new(), Vec::new());
    };
    let clients = pool.warm_clients_for_root(&canon_root).await;
    if clients.is_empty() {
        return (Vec::new(), Vec::new());
    }

    // LSP workspace/symbol works best on a concise identifier/stem rather than a long natural sentence.
    let lsp_query = select_warm_lsp_query(trimmed);
    if lsp_query.is_empty() {
        return (Vec::new(), Vec::new());
    }

    let deadline = Instant::now() + budget;
    let mut symbols = Vec::new();
    let mut servers_used = Vec::new();

    for (server_name, client) in clients {
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        if rem < Duration::from_millis(15) {
            break;
        }
        if !client
            .supports("workspaceSymbolProvider", "workspace/symbol")
            .await
        {
            continue;
        }
        let req = client.request("workspace/symbol", json!({ "query": lsp_query }), rem);
        if let Ok(Ok(Value::Array(items))) = tokio::time::timeout(rem, req).await {
            servers_used.push(server_name.clone());
            for item in items.into_iter().take(40) {
                let simp = simplify_location_item(&canon_root, item);
                let Some(path) = simp.get("path").and_then(Value::as_str) else {
                    continue;
                };
                if path.is_empty()
                    || path.starts_with("..")
                    || path.starts_with('/')
                    || path.starts_with("file:")
                {
                    continue;
                }
                let Some(name) = simp.get("name").and_then(Value::as_str) else {
                    continue;
                };
                let start_line = simp
                    .get("start_line")
                    .and_then(Value::as_u64)
                    .unwrap_or(1) as u32;
                let end_line = simp
                    .get("end_line")
                    .and_then(Value::as_u64)
                    .unwrap_or(u64::from(start_line))
                    .max(u64::from(start_line)) as u32;
                symbols.push(WarmLspSymbol {
                    rel_path: path.replace('\\', "/"),
                    name: name.to_owned(),
                    container: simp
                        .get("container")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned),
                    kind: simp.get("kind").and_then(Value::as_u64),
                    start_line,
                    end_line,
                    server: server_name.clone(),
                });
            }
        }
    }

    (symbols, servers_used)
}

fn select_warm_lsp_query(raw: &str) -> String {
    let trimmed = raw.trim();
    if !trimmed.contains(char::is_whitespace) {
        let cut = trimmed.floor_char_boundary(64.min(trimmed.len()));
        return trimmed[..cut].to_owned();
    }
    let filler = [
        "where", "how", "what", "when", "which", "does", "find", "search", "locate", "show",
        "logic", "code", "file", "function", "method", "struct", "class", "the", "and", "for",
        "with", "from", "into",
    ];
    let mut best: Option<&str> = None;
    for word in trimmed.split_whitespace() {
        let clean = word.trim_matches(|c: char| !c.is_alphanumeric() && c != '_');
        if clean.len() < 3 || !clean.is_ascii() {
            continue;
        }
        let lower = clean.to_ascii_lowercase();
        if filler.contains(&lower.as_str()) {
            continue;
        }
        let is_better = match best {
            None => true,
            Some(prev) => {
                let cur_ident = clean.contains('_')
                    || (clean.bytes().any(|b| b.is_ascii_uppercase())
                        && clean.bytes().any(|b| b.is_ascii_lowercase()));
                let prev_ident = prev.contains('_')
                    || (prev.bytes().any(|b| b.is_ascii_uppercase())
                        && prev.bytes().any(|b| b.is_ascii_lowercase()));
                (cur_ident && !prev_ident) || (cur_ident == prev_ident && clean.len() > prev.len())
            }
        };
        if is_better {
            best = Some(clean);
        }
    }
    best.unwrap_or("")
        .chars()
        .take(64)
        .collect()
}

fn auto_lsp_disabled() -> bool {
    std::env::var("OMP_DISABLE_AUTO_LSP")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

/// Non-blocking background LSP pre-warm triggered when reading source files (`smart_read` / `code_summary`).
/// Silently skips non-code files, uninstalled servers, or scratch files without project markers.
pub fn spawn_prewarm_for_file(pool: Arc<LspPool>, root: PathBuf, file: PathBuf) {
    if auto_lsp_disabled() {
        return;
    }
    tokio::spawn(async move {
        let Ok(canon_root) = resolve_root(&root) else {
            return;
        };
        let Ok(abs) = resolve_file_in_root(&canon_root, &file) else {
            return;
        };
        let Ok(defs) = load_definitions(&canon_root) else {
            return;
        };
        let idle_timeout = load_idle_timeout(&canon_root).ok().flatten();
        let candidates = select_servers(&defs, &canon_root, Some(&abs), "diagnostics");
        let Some(srv) = candidates
            .into_iter()
            .find(|s| !s.def.is_linter && has_project_marker(&canon_root, &abs, &s.def))
        else {
            return;
        };
        if !pool.try_begin_prewarm(&srv).await {
            return;
        }
        if let Ok(client) = get_or_start_server(
            &pool,
            &defs,
            &canon_root,
            &srv,
            Duration::from_secs(20),
            idle_timeout,
        )
        .await
        {
            let _ = client.sync_file(&abs).await;
        }
        pool.end_prewarm(&srv).await;
    });
}

/// Automatic bounded post-edit diagnostics run after `batch_edit` / `ast_edit` writes.
/// Returns `None` when auto-LSP is disabled or no changed file matches an installed project LSP.
pub async fn collect_post_edit_diagnostics(
    pool: &Arc<LspPool>,
    root: &Path,
    changed_files: &[PathBuf],
    budget: Duration,
) -> Option<Value> {
    if auto_lsp_disabled() || changed_files.is_empty() {
        return None;
    }
    let defs = load_definitions(root).ok()?;
    let idle_timeout = load_idle_timeout(root).ok().flatten();

    let mut unique_files = Vec::new();
    let mut seen = HashSet::new();
    for path in changed_files {
        let abs = crate::path_guard::canonicalize_clean(path).unwrap_or_else(|_| path.clone());
        if abs.is_file() && seen.insert(abs.clone()) {
            unique_files.push(abs);
            if unique_files.len() >= 8 {
                break;
            }
        }
    }
    if unique_files.is_empty() {
        return None;
    }

    let deadline = Instant::now() + budget;
    let mut eligible_files = 0usize;
    let mut files_checked = 0usize;
    let mut total_errors = 0usize;
    let mut total_warnings = 0usize;
    let mut total_emitted = 0usize;
    let mut issue_reports: Vec<Value> = Vec::new();
    let mut warming_files: Vec<String> = Vec::new();

    for abs in unique_files {
        let display = display_relative(root, &abs);
        let candidates: Vec<ResolvedServer> = select_servers(&defs, root, Some(&abs), "diagnostics")
            .into_iter()
            .filter(|s| has_project_marker(root, &abs, &s.def))
            .collect();
        if candidates.is_empty() {
            continue;
        }
        eligible_files += 1;

        let mut selected: Vec<&ResolvedServer> = Vec::new();
        if is_vue_file(&abs) {
            selected.extend(candidates.iter().filter(|s| !s.def.is_linter));
        } else if let Some(primary) = candidates.iter().find(|s| !s.def.is_linter) {
            selected.push(primary);
        }
        selected.extend(candidates.iter().filter(|s| s.def.is_linter));

        let mut file_diags: Vec<Value> = Vec::new();
        let mut file_errors = 0usize;
        let mut file_warnings = 0usize;
        let mut file_timed_out = false;
        let mut file_checked_any = false;

        for srv in selected {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                file_timed_out = true;
                break;
            };
            if remaining < Duration::from_millis(120) {
                file_timed_out = true;
                break;
            }
            let fut = async {
                let client =
                    get_or_start_server(pool, &defs, root, srv, remaining, idle_timeout).await?;
                let _ = client.reconcile_open_files().await;
                let _ = client.sync_file(&abs).await;
                let _ = client
                    .wait_for_index(remaining.min(Duration::from_millis(1_200)))
                    .await;
                let items = client.diagnostics(&abs, remaining).await?;
                Ok::<Vec<Value>, anyhow::Error>(items)
            };
            match tokio_timeout(remaining, fut).await {
                Ok(Ok(items)) => {
                    file_checked_any = true;
                    for item in items {
                        let formatted = format_diagnostic(&srv.def.name, &item);
                        match formatted["severity"].as_str() {
                            Some("error") => {
                                file_errors += 1;
                                if file_diags.len() < 15 && total_emitted < 30 {
                                    file_diags.push(formatted);
                                    total_emitted += 1;
                                }
                            }
                            Some("warning") => {
                                file_warnings += 1;
                                if file_diags.len() < 15 && total_emitted < 30 {
                                    file_diags.push(formatted);
                                    total_emitted += 1;
                                }
                            }
                            _ => {}
                        }
                    }
                }
                Ok(Err(_)) => {}
                Err(_) => {
                    file_timed_out = true;
                }
            }
        }

        if file_checked_any {
            files_checked += 1;
        }
        if file_timed_out {
            warming_files.push(display.clone());
            spawn_prewarm_for_file(Arc::clone(pool), root.to_path_buf(), abs.clone());
        }
        total_errors += file_errors;
        total_warnings += file_warnings;
        if !file_diags.is_empty() {
            issue_reports.push(json!({
                "file": display,
                "error_count": file_errors,
                "warning_count": file_warnings,
                "diagnostics": file_diags,
            }));
        }
    }

    if eligible_files == 0 {
        return None;
    }
    if total_errors > 0 || total_warnings > 0 {
        let mut out = json!({
            "status": "issues",
            "files_checked": files_checked,
            "error_count": total_errors,
            "warning_count": total_warnings,
            "reports": issue_reports,
        });
        if !warming_files.is_empty() {
            out["warming_files"] = json!(warming_files);
        }
        return Some(out);
    }
    if !warming_files.is_empty() {
        return Some(json!({
            "status": "warming",
            "files_checked": files_checked,
            "warming_files": warming_files,
            "note": "LSP warming in background; next edit or lsp(diagnostics) will include diagnostics.",
        }));
    }
    if files_checked > 0 {
        return Some(json!({
            "status": "clean",
            "files_checked": files_checked,
            "error_count": 0,
            "warning_count": 0,
        }));
    }
    None
}

const MAX_DIAGNOSTICS_PER_FILE: usize = 25;
const MAX_DIAGNOSTICS_BATCH_TOTAL: usize = 40;

fn diagnostic_severity_rank(item: &Value) -> u8 {
    match item.get("severity").and_then(Value::as_str) {
        Some("error") => 0,
        Some("warning") => 1,
        Some("info") => 2,
        Some("hint") => 3,
        _ => 4,
    }
}

fn prioritize_and_cap_diagnostics(
    mut diags: Vec<Value>,
    limit: usize,
) -> (Vec<Value>, usize, usize, usize) {
    let total_count = diags.len();
    let error_count = diags
        .iter()
        .filter(|d| d.get("severity").and_then(Value::as_str) == Some("error"))
        .count();
    let warning_count = diags
        .iter()
        .filter(|d| d.get("severity").and_then(Value::as_str) == Some("warning"))
        .count();
    diags.sort_by(|a, b| {
        diagnostic_severity_rank(a)
            .cmp(&diagnostic_severity_rank(b))
            .then_with(|| {
                a.get("line")
                    .and_then(Value::as_u64)
                    .cmp(&b.get("line").and_then(Value::as_u64))
            })
            .then_with(|| {
                a.get("column")
                    .and_then(Value::as_u64)
                    .cmp(&b.get("column").and_then(Value::as_u64))
            })
    });
    diags.truncate(limit);
    (diags, total_count, error_count, warning_count)
}

fn format_diagnostic(server: &str, item: &Value) -> Value {
    let sev = match item.get("severity").and_then(Value::as_u64) {
        Some(1) => "error",
        Some(2) => "warning",
        Some(3) => "info",
        Some(4) => "hint",
        _ => "diagnostic",
    };
    let start_line = item.pointer("/range/start/line").and_then(Value::as_u64).map(|n| n + 1);
    let start_col = item.pointer("/range/start/character").and_then(Value::as_u64).map(|n| n + 1);
    let end_line = item.pointer("/range/end/line").and_then(Value::as_u64).map(|n| n + 1);
    json!({
        "server": server,
        "severity": sev,
        "line": start_line,
        "column": start_col,
        "end_line": end_line,
        "code": item.get("code"),
        "source": item.get("source"),
        "message": item.get("message"),
    })
}

fn simplify_locations(root: &Path, val: Value) -> Value {
    match val {
        Value::Null => Value::Array(Vec::new()),
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|item| simplify_location_item(root, item))
                .collect(),
        ),
        single => Value::Array(vec![simplify_location_item(root, single)]),
    }
}

fn simplify_location_item(root: &Path, item: Value) -> Value {
    let uri = item
        .get("uri")
        .or_else(|| item.get("targetUri"))
        .or_else(|| item.pointer("/location/uri"))
        .and_then(Value::as_str);
    let range = item
        .get("range")
        .or_else(|| item.get("targetSelectionRange"))
        .or_else(|| item.get("targetRange"))
        .or_else(|| item.pointer("/location/range"));

    if let (Some(uri), Some(range)) = (uri, range) {
        let canonical_root =
            crate::path_guard::canonicalize_clean(root).unwrap_or_else(|_| root.to_path_buf());
        let path = file_uri_to_path(uri)
            .map(|p| {
                let normalized = crate::path_guard::canonicalize_clean(&p).unwrap_or(p);
                display_relative(&canonical_root, &normalized)
            })
            .unwrap_or_else(|_| uri.to_owned());
        let mut obj = json!({
            "path": path,
            "start_line": range.pointer("/start/line").and_then(Value::as_u64).map(|n| n + 1),
            "start_column": range.pointer("/start/character").and_then(Value::as_u64).map(|n| n + 1),
            "end_line": range.pointer("/end/line").and_then(Value::as_u64).map(|n| n + 1),
        });
        if let Some(name) = item.get("name") {
            obj["name"] = name.clone();
        }
        if let Some(kind) = item.get("kind") {
            obj["kind"] = kind.clone();
        }
        if let Some(container) = item.get("containerName") {
            obj["container"] = container.clone();
        }
        return obj;
    }
    item
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prioritize_and_cap_diagnostics_keeps_errors_first() {
        let mut items = Vec::new();
        for i in 0..80u64 {
            items.push(json!({
                "server": "gopls",
                "severity": if i % 2 == 0 { "warning" } else { "hint" },
                "line": i + 1,
                "column": 1,
                "message": format!("note {i}"),
            }));
        }
        for i in 0..5u64 {
            items.push(json!({
                "server": "gopls",
                "severity": "error",
                "line": 200 + i,
                "column": 1,
                "message": format!("err {i}"),
            }));
        }

        let (capped, total, errs, warns) = prioritize_and_cap_diagnostics(items, 50);
        assert_eq!(total, 85);
        assert_eq!(errs, 5);
        assert_eq!(warns, 40);
        assert_eq!(capped.len(), 50);
        for d in &capped[..5] {
            assert_eq!(d["severity"], "error");
        }
        assert_eq!(capped[5]["severity"], "warning");
    }

    #[test]
    fn analyzer_status_lacks_crate_matches_rust_analyzer_message() {
        assert!(LspClient::analyzer_status_lacks_crate(&json!(
            "Health: warning\nFile: foo.rs\nDoes not belong to any crate"
        )));
        assert!(!LspClient::analyzer_status_lacks_crate(&json!(
            "Health: ok\nCrate: omp-toolkit"
        )));
        assert!(!LspClient::analyzer_status_lacks_crate(&Value::Null));
    }
}
