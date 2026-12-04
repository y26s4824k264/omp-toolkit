//! Authenticated loopback TCP bridge exposing `omp-toolkit`'s in-process engines
//! (`code_ast`, `lsp`, `shell`, `minimize`, `path_guard`) to persistent `eval` workers
//! across macOS, Linux, and Windows.

use std::{
    collections::hash_map::RandomState,
    hash::{BuildHasher, Hasher},
    net::SocketAddr,
    path::PathBuf,
    sync::Arc,
};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};

use crate::{
    batch_edit::{self, BatchEditInput},
    code_ast::{self, AstEditInput, AstGrepInput, OutlineInput, SummaryInput},
    conflicts::{self, ConflictsInput},
    lsp::{self, LspInput, pool::LspPool},
    memory::{self, MemoryInput},
    minimize::{self, MinimizeInput},
    path_guard::{read_utf8_file, resolve_file_in_root, resolve_root},
    read_ledger::ReadLedger,
    repo_index::{self, RepoIndexInput},
    shell::{self, ShellInput, ShellPool},
    smart_read::{self, SmartReadInput},
    web_read::{self, WebReadInput},
};
use omp_edit::store::EditStore;

const MAX_READ_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, Deserialize)]
struct BridgeRequest {
    token: String,
    root: PathBuf,
    method: String,
    #[serde(default)]
    params: Value,
}

pub struct EvalBridge {
    addr: SocketAddr,
    token: String,
    task: JoinHandle<()>,
}

impl EvalBridge {
    pub async fn start(
        lsp_pool: Arc<LspPool>,
        shell_pool: Arc<ShellPool>,
        read_ledger: Arc<ReadLedger>,
        edit_store: Arc<EditStore>,
    ) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .context("bind eval loopback bridge")?;
        let addr = listener.local_addr()?;
        let token = generate_token();
        let expected_token = token.clone();

        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _peer)) = listener.accept().await else {
                    break;
                };
                let lsp_pool = Arc::clone(&lsp_pool);
                let shell_pool = Arc::clone(&shell_pool);
                let read_ledger = Arc::clone(&read_ledger);
                let edit_store = Arc::clone(&edit_store);
                let expected = expected_token.clone();
                tokio::spawn(async move {
                    let _ = handle_connection(
                        stream,
                        &expected,
                        lsp_pool,
                        shell_pool,
                        read_ledger,
                        edit_store,
                    )
                    .await;
                });
            }
        });

        Ok(Self { addr, token, task })
    }

    pub fn addr_string(&self) -> String {
        self.addr.to_string()
    }

    pub fn token(&self) -> &str {
        &self.token
    }
}

impl Drop for EvalBridge {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn generate_token() -> String {
    let mut out = String::with_capacity(64);
    for i in 0..4u64 {
        let state = RandomState::new();
        let mut h = state.build_hasher();
        h.write_u64(i);
        h.write_u32(std::process::id());
        out.push_str(&format!("{:016x}", h.finish()));
    }
    out
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

async fn handle_connection(
    stream: TcpStream,
    expected_token: &str,
    lsp_pool: Arc<LspPool>,
    shell_pool: Arc<ShellPool>,
    read_ledger: Arc<ReadLedger>,
    edit_store: Arc<EditStore>,
) -> Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    let n = reader.read_line(&mut line).await?;
    if n == 0 {
        return Ok(());
    }

    let response = match serde_json::from_str::<BridgeRequest>(line.trim()) {
        Ok(req) => {
            if !constant_time_eq(req.token.as_bytes(), expected_token.as_bytes()) {
                json!({ "ok": false, "error": "unauthorized bridge token" })
            } else {
                match dispatch(req, lsp_pool, shell_pool, read_ledger, edit_store).await {
                    Ok(result) => json!({ "ok": true, "result": result }),
                    Err(err) => json!({ "ok": false, "error": format!("{err:#}") }),
                }
            }
        }
        Err(err) => json!({ "ok": false, "error": format!("invalid bridge request: {err}") }),
    };

    let mut wire = serde_json::to_string(&response)?;
    wire.push('\n');
    write_half.write_all(wire.as_bytes()).await?;
    let _ = write_half.shutdown().await;
    Ok(())
}

async fn dispatch(
    req: BridgeRequest,
    lsp_pool: Arc<LspPool>,
    shell_pool: Arc<ShellPool>,
    read_ledger: Arc<ReadLedger>,
    edit_store: Arc<EditStore>,
) -> Result<Value> {
    let root = resolve_root(&req.root)?;
    let mut params = match req.params {
        Value::Object(map) => map,
        Value::Null => serde_json::Map::new(),
        _ => bail!("bridge params must be a JSON object"),
    };
    params.insert("root".into(), json!(root));
    let obj = Value::Object(params);

    match req.method.as_str() {
        "repo_index" => {
            let input: RepoIndexInput = serde_json::from_value(obj)?;
            tokio::task::spawn_blocking(move || repo_index::execute(input)).await?
        }
        "smart_read" => {
            let input: SmartReadInput = serde_json::from_value(obj)?;
            // Programmatic eval scripts do not emit raw files into LLM context, so they
            // must not pollute the LLM's ReadLedger (except explicit ledger_action inspection).
            let ledger_opt = input
                .ledger_action
                .is_some()
                .then(|| Arc::clone(&read_ledger));
            let text = tokio::task::spawn_blocking(move || {
                smart_read::execute(input, ledger_opt.as_deref(), Some(&edit_store))
            })
            .await??;
            Ok(Value::String(text))
        }
        "memory" => {
            let input: MemoryInput = serde_json::from_value(obj)?;
            tokio::task::spawn_blocking(move || memory::execute(input)).await?
        }
        "web_read" => {
            let mut m = obj;
            if let Some(map) = m.as_object_mut() {
                map.remove("root");
            }
            let input: WebReadInput = serde_json::from_value(m)?;
            web_read::execute(input).await
        }
        "outline" => {
            let input: OutlineInput = serde_json::from_value(obj)?;
            tokio::task::spawn_blocking(move || code_ast::code_outline_with_state(input, None))
                .await?
        }
        "summary" => {
            let input: SummaryInput = serde_json::from_value(obj)?;
            let text = tokio::task::spawn_blocking(move || {
                code_ast::code_summary_with_state(input, None, Some(&edit_store))
            })
            .await??;
            Ok(Value::String(text))
        }
        "ast_grep" => {
            let input: AstGrepInput = serde_json::from_value(obj)?;
            code_ast::ast_grep(input).await
        }
        "ast_edit" => {
            let input: AstEditInput = serde_json::from_value(obj)?;
            code_ast::ast_edit_with_state(input, Some(&read_ledger), Some(&lsp_pool)).await
        }
        "batch_edit" => {
            let input: BatchEditInput = serde_json::from_value(obj)?;
            batch_edit::execute_with_full_state(
                &shell_pool,
                input,
                Some(&read_ledger),
                Some(&edit_store),
                Some(&lsp_pool),
            )
            .await
        }
        "git_conflicts" => {
            let input: ConflictsInput = serde_json::from_value(obj)?;
            conflicts::execute_with_ledger(input, Some(&read_ledger)).await
        }
        "lsp" => {
            let input: LspInput = serde_json::from_value(obj)?;
            lsp::execute(&lsp_pool, input).await
        }
        "shell" => {
            let input: ShellInput = serde_json::from_value(obj)?;
            shell::execute(&shell_pool, input).await
        }
        "minimize" => {
            let mut m = obj;
            if let Some(map) = m.as_object_mut()
                && map.get("output").is_some()
            {
                map.remove("root");
            }
            let input: MinimizeInput = serde_json::from_value(m)?;
            tokio::task::spawn_blocking(move || minimize::minimize_output(input)).await?
        }
        "read" => {
            #[derive(Deserialize)]
            struct ReadParams {
                root: PathBuf,
                file: PathBuf,
                start_line: Option<usize>,
                end_line: Option<usize>,
            }
            let input: ReadParams = serde_json::from_value(obj)?;
            tokio::task::spawn_blocking(move || {
                let root = resolve_root(&input.root)?;
                let abs = resolve_file_in_root(&root, &input.file)?;
                let text = read_utf8_file(&abs, MAX_READ_BYTES)?;
                let lines: Vec<&str> = text.lines().collect();
                let total = lines.len();
                let start = input.start_line.unwrap_or(1).max(1);
                let end = input.end_line.unwrap_or(total).min(total);
                let content = if start > end || total == 0 {
                    String::new()
                } else {
                    lines[start - 1..end].join("\n")
                };
                Ok(json!({
                    "file": input.file,
                    "start_line": start,
                    "end_line": end,
                    "total_lines": total,
                    "content": content,
                }))
            })
            .await?
        }
        other => bail!("unknown omp bridge method '{other}'"),
    }
}
