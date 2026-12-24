//! End-to-end integration tests driving the real `omp-toolkit mcp` binary over stdio,
//! including real persistent LSP & DAP protocol exchanges against lightweight mock servers.

use std::{
    fs,
    path::Path,
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    time::timeout,
};

struct McpHarness {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: i64,
}

impl McpHarness {
    async fn spawn() -> Result<Self> {
        Self::spawn_with_env(&[]).await
    }

    async fn spawn_with_env(extra_env: &[(&str, &std::ffi::OsStr)]) -> Result<Self> {
        let bin = env!("CARGO_BIN_EXE_omp-toolkit");
        let mut cmd = Command::new(bin);
        cmd.arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().context("spawn omp-toolkit mcp")?;
        let stdin = child.stdin.take().context("stdin")?;
        let stdout = BufReader::new(child.stdout.take().context("stdout")?);
        let mut harness = Self {
            child,
            stdin,
            stdout,
            next_id: 0,
        };
        let init = harness
            .request(
                "initialize",
                json!({
                    "protocolVersion": "2024-11-05",
                    "capabilities": {},
                    "clientInfo": { "name": "integration-test", "version": "1.0" }
                }),
            )
            .await?;
        assert_eq!(init["serverInfo"]["name"], "omp-toolkit");
        harness.notify("notifications/initialized", json!({})).await?;
        Ok(harness)
    }

    async fn notify(&mut self, method: &str, params: Value) -> Result<()> {
        let msg = json!({ "jsonrpc": "2.0", "method": method, "params": params });
        self.stdin
            .write_all(format!("{}\n", serde_json::to_string(&msg)?).as_bytes())
            .await?;
        self.stdin.flush().await?;
        Ok(())
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        self.next_id += 1;
        let id = self.next_id;
        let msg = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        self.stdin
            .write_all(format!("{}\n", serde_json::to_string(&msg)?).as_bytes())
            .await?;
        self.stdin.flush().await?;

        let mut line = String::new();
        loop {
            line.clear();
            let n = timeout(Duration::from_secs(15), self.stdout.read_line(&mut line))
                .await
                .context("MCP response timed out")??;
            anyhow::ensure!(n > 0, "MCP server exited before responding to {method}");
            let reply: Value = serde_json::from_str(&line)?;
            if reply.get("id").and_then(Value::as_i64) != Some(id) {
                continue;
            }
            if let Some(err) = reply.get("error") {
                anyhow::bail!("MCP JSON-RPC error: {err}");
            }
            return Ok(reply["result"].clone());
        }
    }

    async fn call_tool(&mut self, name: &str, arguments: Value) -> Result<String> {
        let res = self
            .request("tools/call", json!({ "name": name, "arguments": arguments }))
            .await?;
        if res.get("isError").and_then(Value::as_bool) == Some(true) {
            anyhow::bail!("tool {name} returned error: {}", res["content"]);
        }
        Ok(res["content"][0]["text"]
            .as_str()
            .context("tool result missing text")?
            .to_owned())
    }

    async fn close(mut self) -> Result<()> {
        drop(self.stdin);
        let status = timeout(Duration::from_secs(5), self.child.wait()).await??;
        assert!(status.success(), "MCP exited with {status}");
        Ok(())
    }
}

fn python_executable() -> String {
    for candidate in ["python3", "python"] {
        if let Ok(out) = std::process::Command::new(candidate)
            .arg("--version")
            .output()
            && out.status.success()
        {
            return candidate.to_owned();
        }
    }
    "python3".to_owned()
}

fn write_mock_lsp(dir: &Path) -> Result<()> {
    let script = r#"#!/usr/bin/env python3
import json, sys, os

pid_file = os.path.join(os.getcwd(), ".mock-lsp-starts")
with open(pid_file, "a") as f:
    f.write(f"{os.getpid()}\n")

docs = {}

def read_msg():
    headers = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        if line in (b"\r\n", b"\n"):
            break
        k, v = line.decode("ascii").split(":", 1)
        headers[k.strip().lower()] = v.strip()
    length = int(headers["content-length"])
    return json.loads(sys.stdin.buffer.read(length).decode("utf-8"))

def send(obj):
    body = json.dumps(obj).encode("utf-8")
    sys.stdout.buffer.write(f"Content-Length: {len(body)}\r\n\r\n".encode("ascii") + body)
    sys.stdout.buffer.flush()

while True:
    msg = read_msg()
    if msg is None:
        break
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}

    if method == "initialize":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "capabilities": {
                    "textDocumentSync": 1,
                    "definitionProvider": True,
                    "renameProvider": True,
                    "diagnosticProvider": True
                }
            }
        })
    elif method == "textDocument/didOpen":
        td = params["textDocument"]
        docs[td["uri"]] = td["text"]
    elif method == "textDocument/didChange":
        uri = params["textDocument"]["uri"]
        docs[uri] = params["contentChanges"][-1]["text"]
    elif method == "textDocument/diagnostic":
        uri = params["textDocument"]["uri"]
        text = docs.get(uri, "")
        items = []
        if "BROKEN" in text:
            items.append({
                "severity": 1,
                "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 6}},
                "message": "found BROKEN marker"
            })
        send({"jsonrpc": "2.0", "id": req_id, "result": {"kind": "full", "items": items}})
    elif method == "textDocument/definition":
        uri = params["textDocument"]["uri"]
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "uri": uri,
                "range": {"start": {"line": 0, "character": 3}, "end": {"line": 0, "character": 8}}
            }
        })
    elif method == "textDocument/rename":
        uri = params["textDocument"]["uri"]
        new_name = params["newName"]
        text = docs.get(uri, "")
        idx = text.find("alpha")
        edits = []
        if idx >= 0:
            edits.append({
                "range": {"start": {"line": 0, "character": idx}, "end": {"line": 0, "character": idx + 5}},
                "newText": new_name
            })
        send({"jsonrpc": "2.0", "id": req_id, "result": {"changes": {uri: edits}}})
    elif method == "shutdown":
        send({"jsonrpc": "2.0", "id": req_id, "result": None})
    elif method == "exit":
        break
"#;
    let script_path = dir.join("mock_lsp.py");
    fs::write(&script_path, script)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755))?;
    }
    fs::write(
        dir.join(".lsp.json"),
        serde_json::to_string_pretty(&json!({
            "servers": {
                "mock-lsp": {
                    "command": python_executable(),
                    "args": [script_path.to_string_lossy()],
                    "fileTypes": [".mock"],
                    "rootMarkers": [".lsp.json"]
                }
            }
        }))?,
    )?;
    Ok(())
}

fn write_mock_dap(dir: &Path) -> Result<()> {
    let script = r#"#!/usr/bin/env python3
import json, sys

seq = 0
def read_msg():
    headers = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        if line in (b"\r\n", b"\n"):
            break
        k, v = line.decode("ascii").split(":", 1)
        headers[k.strip().lower()] = v.strip()
    length = int(headers["content-length"])
    return json.loads(sys.stdin.buffer.read(length).decode("utf-8"))

def send(obj):
    global seq
    seq += 1
    obj["seq"] = seq
    body = json.dumps(obj).encode("utf-8")
    sys.stdout.buffer.write(f"Content-Length: {len(body)}\r\n\r\n".encode("ascii") + body)
    sys.stdout.buffer.flush()

while True:
    msg = read_msg()
    if msg is None:
        break
    cmd = msg.get("command")
    rseq = msg.get("seq")
    args = msg.get("arguments") or {}

    if cmd == "initialize":
        send({"type": "response", "request_seq": rseq, "command": cmd, "success": True,
              "body": {"supportsConfigurationDoneRequest": True}})
        send({"type": "event", "event": "initialized", "body": {}})
    elif cmd == "launch":
        send({"type": "response", "request_seq": rseq, "command": cmd, "success": True, "body": {}})
        send({"type": "event", "event": "output", "body": {"category": "stdout", "output": "hello from debuggee\n"}})
        send({"type": "event", "event": "stopped", "body": {"reason": "entry", "threadId": 1}})
    elif cmd == "configurationDone":
        send({"type": "response", "request_seq": rseq, "command": cmd, "success": True, "body": {}})
    elif cmd == "setBreakpoints":
        bps = [{"verified": True, "line": bp["line"]} for bp in args.get("breakpoints", [])]
        send({"type": "response", "request_seq": rseq, "command": cmd, "success": True, "body": {"breakpoints": bps}})
    elif cmd == "threads":
        send({"type": "response", "request_seq": rseq, "command": cmd, "success": True,
              "body": {"threads": [{"id": 1, "name": "main"}]}})
    elif cmd == "stackTrace":
        send({"type": "response", "request_seq": rseq, "command": cmd, "success": True,
              "body": {"stackFrames": [{"id": 10, "name": "main", "line": 4, "column": 1}], "totalFrames": 1}})
    elif cmd == "evaluate":
        expr = args.get("expression", "")
        send({"type": "response", "request_seq": rseq, "command": cmd, "success": True,
              "body": {"result": f"eval({expr})=42", "type": "int", "variablesReference": 0}})
    elif cmd == "disconnect":
        send({"type": "response", "request_seq": rseq, "command": cmd, "success": True, "body": {}})
        break
    else:
        send({"type": "response", "request_seq": rseq, "command": cmd, "success": True, "body": {}})
"#;
    let script_path = dir.join("mock_dap.py");
    fs::write(&script_path, script)?;
    fs::write(
        dir.join(".dap.json"),
        serde_json::to_string_pretty(&json!({
            "adapters": {
                "mock-dap": {
                    "command": python_executable(),
                    "args": [script_path.to_string_lossy()],
                    "languages": ["mock"],
                    "fileTypes": [".mock"]
                }
            }
        }))?,
    )?;
    Ok(())
}

#[tokio::test]
async fn mcp_exposes_lean_8_tool_surface_and_runs_persistent_lsp_and_dap() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = omp_toolkit::path_guard::canonicalize_clean(temp.path())?;
    fs::write(
        root.join("demo.rs"),
        "pub fn compute(x: i32) -> i32 {\n    let a = x + 1;\n    let b = a * 2;\n    let c = b + 3;\n    let d = c + 4;\n    old_fn(d)\n}\n",
    )?;
    fs::write(
        root.join("conflict.rs"),
        "fn main() {\n<<<<<<< HEAD\n    let v = 1;\n||||||| base\n    let v = 0;\n=======\n    let v = 2;\n>>>>>>> feat\n}\n",
    )?;
    fs::write(root.join("sample.mock"), "fn alpha() {}\n")?;
    write_mock_lsp(&root)?;
    write_mock_dap(&root)?;

    let mut mcp = McpHarness::spawn().await?;

    // 1. Verify exact 14-tool surface
    let list = mcp.request("tools/list", json!({})).await?;
    let mut names: Vec<&str> = list["tools"]
        .as_array()
        .context("tools array")?
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "ast_edit",
            "ast_grep",
            "batch_edit",
            "code_outline",
            "code_summary",
            "debug",
            "eval",
            "git_conflicts",
            "lsp",
            "memory",
            "minimize_output",
            "repo_index",
            "shell",
            "smart_read",
        ]
    );

    // Ensure Antigravity's 7 eager tools stay well under its global eager schema byte cap.
    let eager_names = [
        "repo_index",
        "smart_read",
        "code_summary",
        "batch_edit",
        "lsp",
        "shell",
        "memory",
    ];
    let eager_schema_bytes: usize = list["tools"]
        .as_array()
        .context("tools array")?
        .iter()
        .filter(|t| eager_names.contains(&t["name"].as_str().unwrap_or("")))
        .map(|t| {
            serde_json::to_string(&json!({
                "name": t["name"],
                "description": t["description"],
                "parameters": t["inputSchema"],
            }))
            .map(|s| s.len())
            .unwrap_or(0)
        })
        .sum();
    assert!(
        eager_schema_bytes <= 14_500,
        "7 eager tool schemas exceeded 14500B Antigravity budget: {eager_schema_bytes}B"
    );
    // Ensure nested array schemas in `batch_edit` and `shell` are inlined (no `$ref`)
    // so clients that strip `$defs` still show exact field names to the model.
    for inlined_tool in ["batch_edit", "shell"] {
        let tool = list["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == inlined_tool)
            .with_context(|| format!("missing {inlined_tool} tool"))?;
        let raw_schema = serde_json::to_string(&tool["inputSchema"])?;
        assert!(
            !raw_schema.contains("\"$ref\""),
            "{inlined_tool} inputSchema still contains $ref (will collapse to items:{{}} in Antigravity): {raw_schema}"
        );
    }

    // 1b. Persistent shell, Code-Mode eval, and atomic batch_edit over MCP
    let sh_res: Value = serde_json::from_str(
        &mcp.call_tool(
            "shell",
            json!({ "root": root, "command": "echo mcp_shell_ok", "session_id": "it" }),
        )
        .await?,
    )?;
    assert_eq!(sh_res["exit_code"], 0);
    assert!(sh_res["output"].as_str().unwrap().contains("mcp_shell_ok"));

    let eval_res: Value = serde_json::from_str(
        &mcp.call_tool(
            "eval",
            json!({
                "root": root,
                "lang": "py",
                "session_id": "it",
                "code": "o = omp.outline('demo.rs')\no['items'][0]['name']"
            }),
        )
        .await?,
    )?;
    assert_eq!(eval_res["ok"], true, "{eval_res}");
    assert!(eval_res["output"].as_str().unwrap().contains("compute"));

    let batch_res: Value = serde_json::from_str(
        &mcp.call_tool(
            "batch_edit",
            json!({
                "root": root,
                "edits": [
                    { "path": "notes/hello.txt", "create": "alpha\nbeta\n" },
                    { "path": "notes/hello.txt", "hunks": [{ "target": "beta", "replacement": "gamma" }] }
                ]
            }),
        )
        .await
        .unwrap_or_default(),
    )
    .unwrap_or(Value::Null);
    // Duplicate target path in the same batch must be rejected atomically
    assert!(batch_res.is_null());

    let batch_ok: Value = serde_json::from_str(
        &mcp.call_tool(
            "batch_edit",
            json!({
                "root": root,
                "edits": [
                    { "path": "notes/hello.txt", "create": "alpha\nbeta\n" }
                ],
                "verify": "echo batch_verify_ok"
            }),
        )
        .await?,
    )?;
    assert_eq!(batch_ok["files_changed"], 1);
    assert_eq!(batch_ok["verify"]["exit_code"], 0);
    assert!(batch_ok["verify"]["output"].as_str().unwrap().contains("batch_verify_ok"));

    let batch_hunk: Value = serde_json::from_str(
        &mcp.call_tool(
            "batch_edit",
            json!({
                "root": root,
                "edits": [
                    {
                        "path": "notes/hello.txt",
                        "hunks": [
                            { "target": "alpha", "replacement": "ALPHA" },
                            { "target": "beta", "replacement": "BETA" }
                        ]
                    }
                ]
            }),
        )
        .await?,
    )?;
    assert_eq!(batch_hunk["files_changed"], 1);
    assert_eq!(fs::read_to_string(root.join("notes/hello.txt"))?, "ALPHA\nBETA\n");

    // 2. code_summary (folded + syntactic block_line expansion) & code_outline
    let summary = mcp
        .call_tool(
            "code_summary",
            json!({ "root": root, "file": "demo.rs", "unfold_until_lines": 0, "min_body_lines": 3 }),
        )
        .await?;
    assert!(summary.contains("elided"), "{summary}");

    let block_view = mcp
        .call_tool(
            "code_summary",
            json!({ "root": root, "file": "demo.rs", "block_line": 1 }),
        )
        .await?;
    assert!(block_view.contains("demo.rs:L1-L7"), "{block_view}");
    assert!(block_view.contains("old_fn(d)"), "{block_view}");

    let outline: Value = serde_json::from_str(
        &mcp.call_tool("code_outline", json!({ "root": root, "file": "demo.rs" }))
            .await?,
    )?;
    assert_eq!(outline["items"][0]["name"], "compute");

    // 3. Full-repo ast_grep & ast_edit (dry-run then apply)
    let grep_res: Value = serde_json::from_str(
        &mcp.call_tool(
            "ast_grep",
            json!({ "root": root, "patterns": ["old_fn($X)"] }),
        )
        .await?,
    )?;
    assert_eq!(grep_res["total_matches"], 1);

    let dry: Value = serde_json::from_str(
        &mcp.call_tool(
            "ast_edit",
            json!({
                "root": root,
                "rules": [{ "pattern": "old_fn($X)", "rewrite": "new_fn($X)" }]
            }),
        )
        .await?,
    )?;
    assert_eq!(dry["applied"], false);
    assert!(dry["diff"].as_str().unwrap().contains("+    new_fn(d)"));
    assert!(fs::read_to_string(root.join("demo.rs"))?.contains("old_fn(d)"));

    let applied: Value = serde_json::from_str(
        &mcp.call_tool(
            "ast_edit",
            json!({
                "root": root,
                "rules": [{ "pattern": "old_fn($X)", "rewrite": "new_fn($X)" }],
                "apply": true
            }),
        )
        .await?,
    )?;
    assert_eq!(applied["applied"], true);
    assert!(fs::read_to_string(root.join("demo.rs"))?.contains("new_fn(d)"));

    // 4. Persistent LSP: auto background pre-warm on smart_read + automatic post-edit diagnostics + warm reuse
    let _ = mcp
        .call_tool("smart_read", json!({ "root": root, "file": "sample.mock" }))
        .await?;
    let mut warmed = false;
    for _ in 0..40 {
        let st: Value = serde_json::from_str(
            &mcp.call_tool("lsp", json!({ "action": "status", "root": root }))
                .await?,
        )?;
        if st["active_connections"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|c| c["name"] == "mock-lsp"))
        {
            warmed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(warmed, "smart_read should silently pre-warm matching local LSP in background");

    // batch_edit automatically attaches warm `lsp_diagnostics` after writes (default: true).
    let broken_edit: Value = serde_json::from_str(
        &mcp.call_tool(
            "batch_edit",
            json!({
                "root": root,
                "edits": [{
                    "path": "sample.mock",
                    "hunks": [{ "target": "fn alpha() {}", "replacement": "BROKEN fn alpha() {}" }]
                }]
            }),
        )
        .await?,
    )?;
    assert_eq!(broken_edit["files_changed"], 1);
    assert_eq!(broken_edit["lsp_diagnostics"]["status"], "issues", "{broken_edit}");
    assert_eq!(broken_edit["lsp_diagnostics"]["error_count"], 1, "{broken_edit}");

    // Opting out with `diagnostics: false` skips post-edit diagnostics cleanly.
    let fixed_edit: Value = serde_json::from_str(
        &mcp.call_tool(
            "batch_edit",
            json!({
                "root": root,
                "diagnostics": false,
                "edits": [{
                    "path": "sample.mock",
                    "hunks": [{ "target": "BROKEN fn alpha() {}", "replacement": "fn alpha() {}" }]
                }]
            }),
        )
        .await?,
    )?;
    assert_eq!(fixed_edit["files_changed"], 1);
    assert!(fixed_edit.get("lsp_diagnostics").is_none(), "{fixed_edit}");

    let diag1: Value = serde_json::from_str(
        &mcp.call_tool(
            "lsp",
            json!({ "action": "diagnostics", "root": root, "file": "sample.mock" }),
        )
        .await?,
    )?;
    assert_eq!(diag1["reports"][0]["error_count"], 0);

    // Simulate external editor (e.g. Claude Code / Codex) modifying the file directly on disk!
    fs::write(root.join("sample.mock"), "BROKEN fn alpha() {}\n")?;
    let diag2: Value = serde_json::from_str(
        &mcp.call_tool(
            "lsp",
            json!({ "action": "diagnostics", "root": root, "file": "sample.mock" }),
        )
        .await?,
    )?;
    assert_eq!(diag2["reports"][0]["error_count"], 1);

    // Confirm mock LSP was started ONLY ONCE across pre-warm, auto-diagnostics, and explicit calls!
    let starts = fs::read_to_string(root.join(".mock-lsp-starts"))?;
    assert_eq!(starts.lines().count(), 1, "LSP server must stay warm and reused");

    // Rename preview -> apply
    let rename_preview: Value = serde_json::from_str(
        &mcp.call_tool(
            "lsp",
            json!({
                "action": "rename",
                "root": root,
                "file": "sample.mock",
                "symbol": "alpha",
                "new_name": "beta"
            }),
        )
        .await?,
    )?;
    assert_eq!(rename_preview["applied"], false);
    assert!(rename_preview["diff"].as_str().unwrap().contains("beta"));

    let rename_apply: Value = serde_json::from_str(
        &mcp.call_tool(
            "lsp",
            json!({
                "action": "rename",
                "root": root,
                "file": "sample.mock",
                "symbol": "alpha",
                "new_name": "beta",
                "apply": true
            }),
        )
        .await?,
    )?;
    assert_eq!(rename_apply["applied"], true);
    assert!(fs::read_to_string(root.join("sample.mock"))?.contains("fn beta()"));

    // 5. Persistent DAP: launch -> breakpoint -> stack_trace -> evaluate -> output -> terminate
    let launch: Value = serde_json::from_str(
        &mcp.call_tool(
            "debug",
            json!({
                "action": "launch",
                "root": root,
                "program": "sample.mock",
                "adapter": "mock-dap"
            }),
        )
        .await?,
    )?;
    assert_eq!(launch["snapshot"]["status"], "stopped");

    let bp: Value = serde_json::from_str(
        &mcp.call_tool(
            "debug",
            json!({ "action": "set_breakpoint", "root": root, "file": "sample.mock", "line": 1 }),
        )
        .await?,
    )?;
    assert_eq!(bp["breakpoints"][0]["verified"], true);

    let eval_res: Value = serde_json::from_str(
        &mcp.call_tool("debug", json!({ "action": "evaluate", "expression": "x + 1" }))
            .await?,
    )?;
    assert_eq!(eval_res["result"], "eval(x + 1)=42");

    let out_res: Value = serde_json::from_str(
        &mcp.call_tool("debug", json!({ "action": "output", "clear": true }))
            .await?,
    )?;
    assert!(out_res["output"].as_str().unwrap().contains("hello from debuggee"));

    let term: Value = serde_json::from_str(
        &mcp.call_tool("debug", json!({ "action": "terminate" })).await?,
    )?;
    assert!(term["terminated"].as_str().unwrap().starts_with("dbg-"));

    // 6. minimize_output (with non-zero exit code)
    let min_res: Value = serde_json::from_str(
        &mcp.call_tool(
            "minimize_output",
            json!({
                "command": "cargo test",
                "exit_code": 101,
                "output": "running 2 tests\ntest ok_one ... ok\ntest bad_one ... FAILED\n\nfailures:\n    bad_one\n\ntest result: FAILED. 1 passed; 1 failed\n"
            }),
        )
        .await?,
    )?;
    assert!(min_res["text"].as_str().unwrap().contains("bad_one"));

    // 7. git_conflicts (repo scan + dry-run preview + atomic apply)
    let conflict_scan: Value = serde_json::from_str(
        &mcp.call_tool("git_conflicts", json!({ "action": "scan", "root": root }))
            .await?,
    )?;
    assert_eq!(conflict_scan["files_with_conflicts"], 1);
    assert_eq!(conflict_scan["total_conflicts"], 1);
    assert_eq!(conflict_scan["files"][0]["path"], "conflict.rs");

    let conflict_preview: Value = serde_json::from_str(
        &mcp.call_tool(
            "git_conflicts",
            json!({
                "action": "resolve",
                "root": root,
                "file": "conflict.rs",
                "index": 1,
                "choice": "custom",
                "custom_text": "@ours\n    let merged = true;\n@theirs"
            }),
        )
        .await?,
    )?;
    assert_eq!(conflict_preview["applied"], false);
    assert_eq!(conflict_preview["remaining_conflicts"], 0);
    assert!(conflict_preview["diff"].as_str().unwrap().contains("+    let merged = true;"));

    let conflict_apply: Value = serde_json::from_str(
        &mcp.call_tool(
            "git_conflicts",
            json!({
                "action": "resolve",
                "root": root,
                "file": "conflict.rs",
                "index": 1,
                "choice": "theirs",
                "apply": true
            }),
        )
        .await?,
    )?;
    assert_eq!(conflict_apply["applied"], true);
    assert_eq!(fs::read_to_string(root.join("conflict.rs"))?, "fn main() {\n    let v = 2;\n}\n");

    mcp.close().await?;

    // 8. Native Antigravity `session-start` CLI hook
    let mut hook = Command::new(env!("CARGO_BIN_EXE_omp-toolkit"))
        .arg("session-start")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("spawn omp-toolkit session-start")?;
    if let Some(mut stdin) = hook.stdin.take() {
        let payload = json!({ "workspacePaths": [root] }).to_string();
        stdin.write_all(payload.as_bytes()).await?;
        stdin.shutdown().await?;
    }
    let hook_out = timeout(Duration::from_secs(10), hook.wait_with_output())
        .await
        .context("wait for session-start")??;
    assert!(hook_out.status.success(), "session-start must exit 0");
    let hook_json: Value = serde_json::from_slice(&hook_out.stdout)?;
    let snap = hook_json["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .context("session-start systemMessage")?;
    assert!(snap.contains("[omp-toolkit startup snapshot]"), "{snap}");
    assert!(snap.len() <= 2_400, "snapshot exceeded 2400 bytes: {}", snap.len());

    Ok(())
}

#[tokio::test]
async fn mcp_v21_repo_index_smart_read_ledger_hashline_memory_web_and_eval() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = omp_toolkit::path_guard::canonicalize_clean(temp.path())?;
    let cache_dir = tempfile::tempdir()?;
    let index_dir = cache_dir.path().join("idx");
    let mem_db = cache_dir.path().join("memory.sqlite");

    fs::create_dir_all(root.join("src"))?;
    fs::create_dir_all(root.join("packages/core"))?;
    fs::write(root.join("packages/core/AGENTS.md"), "# Core package rules\n")?;
    let mut lines = Vec::new();
    for i in 1..=35 {
        lines.push(format!("pub fn helper_{i}(x: i32) -> i32 {{ x + {i} }}"));
    }
    fs::write(
        root.join("src/engine.rs"),
        format!(
            "pub struct OrderPipeline;\nimpl OrderPipeline {{\n    pub fn calculate_discount(total: i32) -> i32 {{ total - 5 }}\n}}\n{}\n",
            lines.join("\n")
        ),
    )?;
    fs::write(
        root.join("src/api.rs"),
        "use crate::engine::OrderPipeline;\npub fn checkout(total: i32) -> i32 { OrderPipeline::calculate_discount(total) }\n",
    )?;
    fs::write(
        root.join("config.json"),
        r#"{"service":"orders","limits":{"max_items":50,"retries":3}}"#,
    )?;

    let mut mcp = McpHarness::spawn_with_env(&[
        ("OMP_INDEX_DIR", index_dir.as_os_str()),
        ("OMP_MEMORY_DB", mem_db.as_os_str()),
    ])
    .await?;

    // 1. repo_index: map, symbols, rank, search, references
    let map: Value = serde_json::from_str(
        &mcp.call_tool("repo_index", json!({ "root": root, "action": "map" }))
            .await?,
    )?;
    assert_eq!(map["total_files"], 4);
    assert!(map["map"].as_str().unwrap().contains("OrderPipeline"));

    let syms: Value = serde_json::from_str(
        &mcp.call_tool(
            "repo_index",
            json!({ "root": root, "action": "symbols", "query": "calculate discount", "refresh": false }),
        )
        .await?,
    )?;
    assert_eq!(syms["items"][0]["name"], "calculate_discount");

    let ranked: Value = serde_json::from_str(
        &mcp.call_tool(
            "repo_index",
            json!({ "root": root, "action": "rank", "query": "OrderPipeline calculate_discount helper_1", "refresh": false }),
        )
        .await?,
    )?;
    assert_eq!(ranked["hits"][0]["file"], "src/engine.rs");

    let searched: Value = serde_json::from_str(
        &mcp.call_tool(
            "repo_index",
            json!({ "root": root, "action": "search", "query": "calculate_discount", "refresh": false }),
        )
        .await?,
    )?;
    assert_eq!(searched["hits"][0]["file"], "src/engine.rs");
    assert_eq!(searched["hits"][0]["symbol"], "calculate_discount");

    let refs: Value = serde_json::from_str(
        &mcp.call_tool(
            "repo_index",
            json!({ "root": root, "action": "references", "query": "OrderPipeline", "refresh": false }),
        )
        .await?,
    )?;
    assert!(refs["references"].as_array().unwrap().iter().any(|r| r["file"] == "src/api.rs"));

    // 2. smart_read + ReadLedger dedup + hashline tag -> batch_edit(mode="hashline") -> delta diff
    let sr1 = mcp
        .call_tool("smart_read", json!({ "root": root, "file": "src/engine.rs" }))
        .await?;
    assert!(sr1.starts_with("[src/engine.rs#"), "{sr1}");
    let tag = sr1
        .lines()
        .next()
        .unwrap()
        .split('#')
        .nth(1)
        .unwrap()
        .split(']')
        .next()
        .unwrap()
        .to_owned();

    // Identical re-read hits UNCHANGED capsule
    let sr2 = mcp
        .call_tool("smart_read", json!({ "root": root, "file": "src/engine.rs" }))
        .await?;
    assert!(sr2.contains("[UNCHANGED] src/engine.rs"), "{sr2}");

    // force=true bypasses capsule
    let sr_forced = mcp
        .call_tool(
            "smart_read",
            json!({ "root": root, "file": "src/engine.rs", "force": true }),
        )
        .await?;
    assert!(sr_forced.contains("calculate_discount"), "{sr_forced}");

    // Feed hashline tag directly into batch_edit(mode="hashline")!
    let hl_payload = format!(
        "[src/engine.rs#{tag}]\nPUT 3.=3:\n+    pub fn calculate_discount(total: i32) -> i32 {{ total - 10 }}\n"
    );
    let hl_edit: Value = serde_json::from_str(
        &mcp.call_tool(
            "batch_edit",
            json!({ "root": root, "mode": "hashline", "payload": hl_payload }),
        )
        .await?,
    )?;
    assert_eq!(hl_edit["files_changed"], 1);
    assert!(fs::read_to_string(root.join("src/engine.rs"))?.contains("total - 10"));

    // JSON query via smart_read
    let jq_out: Value = serde_json::from_str(
        &mcp.call_tool(
            "smart_read",
            json!({ "root": root, "file": "config.json", "json_query": ".limits.max_items" }),
        )
        .await?,
    )?;
    assert_eq!(jq_out, json!(50));

    // 3. memory retain -> recall -> file edit -> stale_files detection
    let mem_saved: Value = serde_json::from_str(
        &mcp.call_tool(
            "memory",
            json!({
                "action": "retain",
                "root": root,
                "title": "Order Discount Flow",
                "content": "checkout delegates to OrderPipeline::calculate_discount",
                "kind": "architecture",
                "files": ["src/api.rs"],
                "importance": 0.95
            }),
        )
        .await?,
    )?;
    assert!(mem_saved["id"].as_i64().is_some());

    fs::write(
        root.join("src/api.rs"),
        "use crate::engine::OrderPipeline;\npub fn checkout(total: i32) -> i32 { OrderPipeline::calculate_discount(total + 1) }\n",
    )?;
    let mem_recalled: Value = serde_json::from_str(
        &mcp.call_tool(
            "memory",
            json!({ "action": "recall", "root": root, "query": "discount checkout" }),
        )
        .await?,
    )?;
    assert_eq!(mem_recalled["items"][0]["stale_files"][0], "src/api.rs");

    // 4. eval Python bridge calling omp.repo_index & omp.memory
    let eval_res: Value = serde_json::from_str(
        &mcp.call_tool(
            "eval",
            json!({
                "root": root,
                "lang": "py",
                "code": "m = omp.repo_index('symbols', query='checkout'); n = omp.memory('list'); print(m['count'], n['count'])"
            }),
        )
        .await?,
    )?;
    assert_eq!(eval_res["ok"], true, "{eval_res}");
    assert!(eval_res["output"].as_str().unwrap_or("").contains("1 1"), "{eval_res}");

    mcp.close().await?;

    // 5. session-start surfaces nested AGENTS.md + cached repo index + project memory!
    let mut hook = Command::new(env!("CARGO_BIN_EXE_omp-toolkit"))
        .arg("session-start")
        .env("OMP_INDEX_DIR", &index_dir)
        .env("OMP_MEMORY_DB", &mem_db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("spawn session-start")?;
    if let Some(mut stdin) = hook.stdin.take() {
        stdin
            .write_all(json!({ "workspacePaths": [root] }).to_string().as_bytes())
            .await?;
        stdin.shutdown().await?;
    }
    let hook_out = timeout(Duration::from_secs(10), hook.wait_with_output()).await??;
    assert!(hook_out.status.success());
    let hook_json: Value = serde_json::from_slice(&hook_out.stdout)?;
    let snap = hook_json["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .unwrap();
    assert!(snap.contains("packages/core/AGENTS.md"), "{snap}");
    assert!(snap.contains("Index:"), "{snap}");
    assert!(snap.contains("Order Discount Flow"), "{snap}");
    assert!(snap.len() <= 2_400, "len {}", snap.len());

    Ok(())
}

#[tokio::test]
async fn lsp_rename_opens_unopened_externally_edited_targets() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = omp_toolkit::path_guard::canonicalize_clean(dir.path())?;

    let api_path = root.join("api.mock");
    let consumer_path = root.join("consumer.mock");
    let initial_api = "fn record_task() { 1 }\n";
    let initial_consumer = "use api::record_task;\nlet v = record_task();\n";
    fs::write(&api_path, initial_api)?;
    fs::write(&consumer_path, initial_consumer)?;

    let script = r#"#!/usr/bin/env python3
import json, pathlib, re, sys

docs = {}
root = pathlib.Path(sys.argv[1]).resolve()
stale_index = {}
for name in ("api.mock", "consumer.mock"):
    p = (root / name).resolve()
    stale_index[p.as_uri()] = p.read_text(encoding="utf-8")

def read_msg():
    headers = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        if line in (b"\r\n", b"\n"):
            break
        k, v = line.decode("ascii").split(":", 1)
        headers[k.strip().lower()] = v.strip()
    length = int(headers.get("content-length", "0"))
    if length <= 0:
        return None
    return json.loads(sys.stdin.buffer.read(length).decode("utf-8"))

def send(obj):
    body = json.dumps(obj).encode("utf-8")
    sys.stdout.buffer.write(f"Content-Length: {len(body)}\r\n\r\n".encode("ascii") + body)
    sys.stdout.buffer.flush()

while True:
    msg = read_msg()
    if msg is None:
        break
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}

    if method == "initialize":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "capabilities": {
                    "textDocumentSync": 1,
                    "renameProvider": True,
                    "definitionProvider": True
                }
            }
        })
    elif method == "textDocument/didOpen":
        td = params["textDocument"]
        docs[td["uri"]] = td["text"]
    elif method == "textDocument/didChange":
        uri = params["textDocument"]["uri"]
        docs[uri] = params["contentChanges"][-1]["text"]
    elif method == "textDocument/definition":
        uri = params["textDocument"]["uri"]
        send({"jsonrpc": "2.0", "id": req_id, "result": {"uri": uri, "range": {"start": {"line": 0, "character": 3}, "end": {"line": 0, "character": 14}}}})
    elif method == "textDocument/rename":
        new_name = params["newName"]
        changes = {}
        for uri, indexed_text in stale_index.items():
            text = docs.get(uri, indexed_text)
            edits = []
            for lno, line in enumerate(text.splitlines()):
                for m in re.finditer(r"\brecord_task\b", line):
                    edits.append({
                        "range": {
                            "start": {"line": lno, "character": m.start()},
                            "end": {"line": lno, "character": m.end()},
                        },
                        "newText": new_name,
                    })
            if edits:
                changes[uri] = edits
        send({"jsonrpc": "2.0", "id": req_id, "result": {"changes": changes}})
    elif method == "shutdown":
        send({"jsonrpc": "2.0", "id": req_id, "result": None})
    elif method == "exit":
        break
"#;
    let script_path = root.join("mock_rename_lsp.py");
    fs::write(&script_path, script)?;
    fs::write(
        root.join(".lsp.json"),
        serde_json::to_string_pretty(&json!({
            "servers": {
                "mock-rename-lsp": {
                    "command": python_executable(),
                    "args": [script_path.to_string_lossy(), root.to_string_lossy()],
                    "fileTypes": [".mock"],
                    "rootMarkers": [".lsp.json"]
                }
            }
        }))?,
    )?;

    let pool = omp_toolkit::lsp::pool::LspPool::new();

    // Warm the mock LSP by opening ONLY api.mock (consumer.mock remains unopened in server's stale index).
    let _ = omp_toolkit::lsp::execute(
        &pool,
        omp_toolkit::lsp::LspInput {
            root: root.clone(),
            action: "definition".into(),
            file: Some("api.mock".into()),
            files: None,
            line: Some(1),
            column: Some(4),
            symbol: None,
            query: None,
            new_name: None,
            apply: None,
            timeout_sec: Some(10),
        },
    )
    .await?;

    // Externally edit consumer.mock on disk (prepending 4 comment lines) while it is NOT open in LSP.
    let prefix = "// external comment 1\n// external comment 2\n// external comment 3\n// external comment 4\n";
    fs::write(&consumer_path, format!("{prefix}{initial_consumer}"))?;

    // Issue rename from api.mock: omp-toolkit must open consumer.mock from disk and re-request rename (#23553).
    let res = omp_toolkit::lsp::execute(
        &pool,
        omp_toolkit::lsp::LspInput {
            root: root.clone(),
            action: "rename".into(),
            file: Some("api.mock".into()),
            files: None,
            line: Some(1),
            column: None,
            symbol: Some("record_task".into()),
            query: None,
            new_name: Some("save_task".into()),
            apply: Some(true),
            timeout_sec: Some(10),
        },
    )
    .await?;
    assert_eq!(res["applied"], true, "{res}");

    let updated_api = fs::read_to_string(&api_path)?;
    let updated_consumer = fs::read_to_string(&consumer_path)?;
    assert_eq!(updated_api, "fn save_task() { 1 }\n");
    assert_eq!(
        updated_consumer,
        format!("{prefix}use api::save_task;\nlet v = save_task();\n")
    );

    pool.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn lsp_retries_content_modified_and_filters_code_action_diagnostics() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = omp_toolkit::path_guard::canonicalize_clean(dir.path())?;
    let sample_path = root.join("sample.mock");
    fs::write(&sample_path, "fn alpha() {}\n// ok\n// ok\nfn beta() {}\n")?;

    let script = r#"#!/usr/bin/env python3
import json, sys

def_attempts = 0

def read_msg():
    headers = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        if line in (b"\r\n", b"\n"):
            break
        k, v = line.decode("ascii").split(":", 1)
        headers[k.strip().lower()] = v.strip()
    length = int(headers.get("content-length", "0"))
    if length <= 0:
        return None
    return json.loads(sys.stdin.buffer.read(length).decode("utf-8"))

def send(obj):
    body = json.dumps(obj).encode("utf-8")
    sys.stdout.buffer.write(f"Content-Length: {len(body)}\r\n\r\n".encode("ascii") + body)
    sys.stdout.buffer.flush()

while True:
    msg = read_msg()
    if msg is None:
        break
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}

    if method == "initialize":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "capabilities": {
                    "textDocumentSync": 1,
                    "definitionProvider": True,
                    "codeActionProvider": True
                }
            }
        })
    elif method == "textDocument/didOpen":
        uri = params["textDocument"]["uri"]
        send({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": {
                "uri": uri,
                "diagnostics": [
                    {
                        "range": {"start": {"line": 0, "character": 3}, "end": {"line": 0, "character": 8}},
                        "severity": 1,
                        "message": "err line 0"
                    },
                    {
                        "range": {"start": {"line": 3, "character": 3}, "end": {"line": 3, "character": 7}},
                        "severity": 1,
                        "message": "err line 3"
                    }
                ]
            }
        })
    elif method == "textDocument/definition":
        def_attempts += 1
        if def_attempts == 1:
            send({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {"code": -32801, "message": "content modified"}
            })
        else:
            uri = params["textDocument"]["uri"]
            send({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "uri": uri,
                    "range": {"start": {"line": 0, "character": 3}, "end": {"line": 0, "character": 8}}
                }
            })
    elif method == "textDocument/codeAction":
        ctx_diags = params.get("context", {}).get("diagnostics", [])
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": [{"title": "fix-alpha", "receivedDiagnostics": ctx_diags}]
        })
    elif method == "shutdown":
        send({"jsonrpc": "2.0", "id": req_id, "result": None})
    elif method == "exit":
        break
"#;
    let script_path = root.join("mock_retry_lsp.py");
    fs::write(&script_path, script)?;
    fs::write(
        root.join(".lsp.json"),
        serde_json::to_string_pretty(&json!({
            "servers": {
                "mock-retry-lsp": {
                    "command": python_executable(),
                    "args": [script_path.to_string_lossy()],
                    "fileTypes": [".mock"],
                    "rootMarkers": [".lsp.json"]
                }
            }
        }))?,
    )?;

    let pool = omp_toolkit::lsp::pool::LspPool::new();

    // 1. Definition transparently retries JSON-RPC -32801 ContentModified (#23702).
    let def_res = omp_toolkit::lsp::execute(
        &pool,
        omp_toolkit::lsp::LspInput {
            root: root.clone(),
            action: "definition".into(),
            file: Some("sample.mock".into()),
            files: None,
            line: Some(1),
            column: Some(4),
            symbol: None,
            query: None,
            new_name: None,
            apply: None,
            timeout_sec: Some(10),
        },
    )
    .await?;
    assert_eq!(def_res["result"][0]["path"], "sample.mock", "{def_res}");

    // Allow the push publishDiagnostics notification to settle, then request code_actions on line 1.
    tokio::time::sleep(Duration::from_millis(80)).await;
    let ca_res = omp_toolkit::lsp::execute(
        &pool,
        omp_toolkit::lsp::LspInput {
            root: root.clone(),
            action: "code_actions".into(),
            file: Some("sample.mock".into()),
            files: None,
            line: Some(1),
            column: Some(4),
            symbol: None,
            query: None,
            new_name: None,
            apply: None,
            timeout_sec: Some(10),
        },
    )
    .await?;
    let diags = ca_res["result"][0]["receivedDiagnostics"]
        .as_array()
        .context("receivedDiagnostics array")?;
    assert_eq!(diags.len(), 1, "expected only line-0 diagnostic: {ca_res}");
    assert_eq!(diags[0]["message"], "err line 0", "{ca_res}");

    pool.shutdown_all().await;
    Ok(())
}
