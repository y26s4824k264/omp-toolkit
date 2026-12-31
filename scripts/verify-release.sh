#!/usr/bin/env bash
# End-to-end release verification harness for omp-toolkit ("Prove It Works").
# Emits a structured TSV evidence table (`check\tstatus\tduration_ms\tdetail`)
# and exits non-zero if any check fails. Zero external network dependencies.

set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

CLEAN_PATH="/usr/bin:/bin:${HOME}/.cargo/bin:${PATH:-}"
TEST_MODE="ci"
PROFILE="debug"

for arg in "$@"; do
  case "$arg" in
    --release) PROFILE="release" ;;
    --skip-workspace-tests|--fast) TEST_MODE="fast" ;;
    --full-workspace) TEST_MODE="full" ;;
    -h|--help)
      echo "Usage: $0 [--release] [--fast|--skip-workspace-tests] [--full-workspace]"
      exit 0
      ;;
    *)
      echo "Unknown option: $arg" >&2
      exit 2
      ;;
  esac
done

TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/omp-verify.XXXXXX")"
EVIDENCE_TSV="${TMP_DIR}/evidence.tsv"
printf "check\tstatus\tduration_ms\tdetail\n" > "$EVIDENCE_TSV"
FAILED=0

cleanup() {
  rm -rf "$TMP_DIR"
}
trap cleanup EXIT

now_ms() {
  python3 -c 'import time; print(int(time.time() * 1000))'
}

sanitize_tsv_cell() {
  local cell
  cell="$(printf '%s' "$1" | tr '\t\r\n' '   ')"
  case "$cell" in
    =*|+*) cell="'${cell}" ;;
    -*|@*) cell="'${cell}" ;;
  esac
  printf '%s' "$cell"
}

record() {
  local name status dur detail
  name="$(sanitize_tsv_cell "$1")"
  status="$(sanitize_tsv_cell "$2")"
  dur="$(sanitize_tsv_cell "$3")"
  detail="$(sanitize_tsv_cell "$4")"
  printf "%s\t%s\t%s\t%s\n" "$name" "$status" "$dur" "$detail" >> "$EVIDENCE_TSV"
  if [ "$2" != "PASS" ]; then
    FAILED=1
  fi
}

run_check() {
  local name="$1"
  shift
  local start end dur log
  log="${TMP_DIR}/${name}.log"
  start="$(now_ms)"
  if "$@" >"$log" 2>&1; then
    end="$(now_ms)"
    dur=$((end - start))
    local summary
    summary="$(tail -n 1 "$log" | tr '\t\r\n' '   ' | cut -c1-120)"
    record "$name" "PASS" "$dur" "${summary:-ok}"
  else
    end="$(now_ms)"
    dur=$((end - start))
    local err
    err="$(tail -n 3 "$log" | tr '\t\r\n' '   ' | cut -c1-160)"
    record "$name" "FAIL" "$dur" "${err:-failed}"
    echo "--- FAILED: ${name} ---" >&2
    tail -n 40 "$log" >&2
  fi
}

# 1. Clippy on omp-toolkit (excluding vendored upstream crates under crates/)
run_check "clippy" env PATH="$CLEAN_PATH" cargo clippy --no-deps --lib --bin omp-toolkit --tests -- -D warnings

run_ci_crate_tests() {
  env PATH="$CLEAN_PATH" cargo test --locked -p omp-toolkit -p omp-diff -p omp-xfs -p omp-vfs -p omp-iso --quiet
  env PATH="$CLEAN_PATH" cargo test --locked -p omp-edit --lib --test apply_patch_exact --quiet
  env PATH="$CLEAN_PATH" cargo test --locked -p omp-ast --no-default-features --quiet
  env PATH="$CLEAN_PATH" cargo test --locked -p omp-shell --test minimizer_fixtures --test background_job_bang --quiet
  env PATH="$CLEAN_PATH" cargo test --locked -p omp-shell --lib -- orphan_jobs --quiet
  env PATH="$CLEAN_PATH" cargo test --locked -p omp-builtins --lib -- direnv --quiet
}

# 2. Test matrix (default: exact CI matrix + synced upstream suites; --fast: omp-toolkit only; --full-workspace: all crates)
if [ "$TEST_MODE" = "ci" ]; then
  run_check "ci_crate_tests" run_ci_crate_tests
elif [ "$TEST_MODE" = "full" ]; then
  # Reset SIGHUP to SIG_DFL via python3 before exec so background/nohup runners with SIGHUP=SIG_IGN
  # don't trip omp-builtins' env::tests::signal_options.
  run_check "workspace_tests" env PATH="$CLEAN_PATH" python3 -c 'import os, signal, sys; signal.signal(signal.SIGHUP, signal.SIG_DFL); os.execvp(sys.argv[1], sys.argv[1:])' cargo test --workspace --quiet
else
  run_check "pkg_tests" env PATH="$CLEAN_PATH" cargo test --lib --tests --quiet
fi

# 3. Build binary for black-box E2E checks
if [ "$PROFILE" = "release" ]; then
  run_check "build_bin" env PATH="$CLEAN_PATH" cargo build --release --bin omp-toolkit --quiet
  BIN="${ROOT_DIR}/target/release/omp-toolkit"
else
  run_check "build_bin" env PATH="$CLEAN_PATH" cargo build --bin omp-toolkit --quiet
  BIN="${ROOT_DIR}/target/debug/omp-toolkit"
fi

# Prepare isolated temp fixture git repo & DB/index dirs so host state is never touched
FIXTURE="${TMP_DIR}/fixture-repo"
MEM_DB="${TMP_DIR}/memory.sqlite"
IDX_DIR="${TMP_DIR}/indexes"
HOOK_STATE="${TMP_DIR}/hook-state"
FAKE_HOME="${TMP_DIR}/home"
mkdir -p "${FIXTURE}/src" "${FIXTURE}/tests" "${FAKE_HOME}"

cat > "${FIXTURE}/Cargo.toml" <<'EOF'
[package]
name = "fixture"
version = "0.1.0"
edition = "2024"
EOF

cat > "${FIXTURE}/src/app.rs" <<'EOF'
pub fn compute_total(n: i32) -> i32 {
    n + 1
}

pub fn unrelated_helper() -> i32 {
    99
}
EOF

cat > "${FIXTURE}/src/caller.rs" <<'EOF'
use crate::app::compute_total;

pub fn handle_order(v: i32) -> i32 {
    compute_total(v)
}
EOF

cat > "${FIXTURE}/tests/app_test.rs" <<'EOF'
#[test]
fn verifies_total() {
    assert_eq!(compute_total(2), 3);
}
EOF

cat > "${FIXTURE}/.env" <<'EOF'
PORT=8080
API_KEY=super_secret_token_999
EOF

git -C "$FIXTURE" init -q
git -C "$FIXTURE" add .
GIT_AUTHOR_NAME=Verify GIT_AUTHOR_EMAIL=verify@example.com \
GIT_COMMITTER_NAME=Verify GIT_COMMITTER_EMAIL=verify@example.com \
  git -C "$FIXTURE" commit -q -m "initial fixture"

# 4. Black-box MCP stdio E2E (14 tools, memory hints, secret redaction, blast_radius, audit/prune, SIGTERM < 1.2s)
run_check "mcp_stdio_e2e" env \
  OMP_MEMORY_DB="$MEM_DB" \
  OMP_INDEX_DIR="$IDX_DIR" \
  python3 - "$BIN" "$FIXTURE" <<'PYEOF'
import json
import os
import signal
import subprocess
import sys
import time

bin_path, fixture = sys.argv[1], os.path.realpath(sys.argv[2])
proc = subprocess.Popen(
    [bin_path, "mcp"],
    stdin=subprocess.PIPE,
    stdout=subprocess.PIPE,
    stderr=subprocess.PIPE,
    text=True,
    bufsize=1,
)

req_id = 0
def rpc(method, params=None):
    global req_id
    req_id += 1
    msg = {"jsonrpc": "2.0", "id": req_id, "method": method}
    if params is not None:
        msg["params"] = params
    proc.stdin.write(json.dumps(msg) + "\n")
    proc.stdin.flush()
    while True:
        line = proc.stdout.readline()
        if not line:
            err = proc.stderr.read()
            raise RuntimeError(f"MCP EOF waiting for {method}: {err}")
        data = json.loads(line)
        if data.get("id") == req_id:
            if "error" in data:
                raise RuntimeError(f"RPC error for {method}: {data['error']}")
            return data["result"]

def notify(method, params=None):
    msg = {"jsonrpc": "2.0", "method": method}
    if params is not None:
        msg["params"] = params
    proc.stdin.write(json.dumps(msg) + "\n")
    proc.stdin.flush()

def call_tool(name, args):
    res = rpc("tools/call", {"name": name, "arguments": args})
    assert not res.get("isError"), f"tool {name} returned error: {res}"
    return res["content"][0]["text"]

rpc("initialize", {
    "protocolVersion": "2024-11-05",
    "capabilities": {},
    "clientInfo": {"name": "verify-release", "version": "1.0"},
})
notify("notifications/initialized")

tools = rpc("tools/list")["tools"]
assert len(tools) == 14, f"expected 14 MCP tools, got {len(tools)}"
by_name = {t["name"]: t["description"] for t in tools}
assert "blast_radius" in by_name["repo_index"], by_name["repo_index"]
assert "audit" in by_name["memory"] and "prune" in by_name["memory"] and "export" in by_name["memory"], by_name["memory"]
assert "redact" in by_name["smart_read"].lower(), by_name["smart_read"]

# Retain pitfall bound to src/app.rs
mem_ret = json.loads(call_tool("memory", {
    "action": "retain",
    "root": fixture,
    "title": "App Total Pitfall",
    "content": "Never overflow compute_total.",
    "kind": "pitfall",
    "files": ["src/app.rs"],
    "importance": 0.9,
}))
assert mem_ret["id"] > 0

# Retain a fresh pitfall bound to src/caller.rs (for hook stale-demotion test)
call_tool("memory", {
    "action": "retain",
    "root": fixture,
    "title": "Caller Fresh Note",
    "content": "Keep handle_order pure.",
    "kind": "convention",
    "files": ["src/caller.rs"],
    "importance": 0.7,
})

# batch_edit dry_run surfaces memory_hints
be_res = json.loads(call_tool("batch_edit", {
    "root": fixture,
    "dry_run": True,
    "edits": [{
        "path": "src/app.rs",
        "hunks": [{"target": "n + 1", "replacement": "n.saturating_add(1)"}],
    }],
}))
assert be_res["memory_hints"][0]["title"] == "App Total Pitfall", be_res

# smart_read surfaces pitfall hint on first read
sr_app = call_tool("smart_read", {"root": fixture, "file": "src/app.rs"})
assert "[omp-memory pitfall #" in sr_app and "App Total Pitfall" in sr_app, sr_app

# smart_read redacts .env by default and yields raw with redact_secrets=false
sr_env = call_tool("smart_read", {"root": fixture, "file": ".env"})
assert "[REDACTED:" in sr_env and "super_secret_token_999" not in sr_env, sr_env
sr_env_raw = call_tool("smart_read", {"root": fixture, "file": ".env", "redact_secrets": False})
assert "super_secret_token_999" in sr_env_raw, sr_env_raw

# Modify src/app.rs -> blast_radius + memory audit/prune dry-run
with open(os.path.join(fixture, "src/app.rs"), "w") as f:
    f.write("pub fn compute_total(n: i32) -> i32 {\n    n.saturating_add(2)\n}\n\npub fn unrelated_helper() -> i32 {\n    99\n}\n")

blast = json.loads(call_tool("repo_index", {"root": fixture, "action": "blast_radius"}))
assert any(s["symbol"] == "compute_total" for s in blast["changed_symbols"]), blast
assert not any(s["symbol"] == "unrelated_helper" for s in blast["changed_symbols"]), blast
assert any(c["file"] == "src/caller.rs" for c in blast["impacted_callers"]), blast
assert any(t["file"] == "tests/app_test.rs" for t in blast["affected_tests"]), blast
assert any(m["title"] == "App Total Pitfall" for m in blast["related_memories"]), blast

audit = json.loads(call_tool("memory", {"root": fixture, "action": "audit"}))
assert audit["summary"]["stale"] >= 1, audit
prune_dry = json.loads(call_tool("memory", {
    "root": fixture,
    "action": "prune",
    "prune_stale": True,
    "apply": False,
}))
assert prune_dry["dry_run"] is True and prune_dry["count"] >= 1, prune_dry

# Graceful SIGTERM shutdown < 1200ms with exit code 0
t0 = time.monotonic()
proc.send_signal(signal.SIGTERM)
rc = proc.wait(timeout=3)
elapsed_ms = int((time.monotonic() - t0) * 1000)
assert rc == 0, f"expected exit code 0 on SIGTERM, got {rc}"
assert elapsed_ms < 1200, f"shutdown too slow: {elapsed_ms}ms"
print(f"14 tools ok; blast_radius/audit/prune/redact ok; SIGTERM exit 0 in {elapsed_ms}ms")
PYEOF

# 5. Hook protocol E2E (session-start <= 2400B + stale demotion; pre-invocation <= 700B)
run_check "hooks_protocol_e2e" env \
  OMP_MEMORY_DB="$MEM_DB" \
  OMP_INDEX_DIR="$IDX_DIR" \
  OMP_HOOK_STATE_DIR="$HOOK_STATE" \
  python3 - "$BIN" "$FIXTURE" <<'PYEOF'
import json
import os
import subprocess
import sys

bin_path, fixture = sys.argv[1], os.path.realpath(sys.argv[2])

ss_in = json.dumps({"workspacePaths": [fixture], "cwd": fixture})
ss_out = subprocess.check_output([bin_path, "session-start"], input=ss_in, text=True)
ss_json = json.loads(ss_out)
snap = ss_json["injectSteps"][0]["systemMessage"]["systemMessage"]
assert len(snap.encode("utf-8")) <= 2400, f"snapshot exceeds 2400B: {len(snap.encode())}"
# Fresh note should appear before stale note
pos_fresh = snap.find("Caller Fresh Note")
pos_stale = snap.find("App Total Pitfall")
assert pos_fresh != -1 and (pos_stale == -1 or pos_fresh < pos_stale), snap

pi_in = json.dumps({
    "conversationId": "verify-conv-1",
    "workspacePaths": [fixture],
    "lastUserInput": "Check handle_order Caller Fresh Note invariant",
})
pi_out = subprocess.check_output([bin_path, "pre-invocation"], input=pi_in, text=True)
pi_json = json.loads(pi_out)
pi_msg = pi_json["injectSteps"][0]["systemMessage"]["systemMessage"]
assert len(pi_msg.encode("utf-8")) <= 700, f"pre-invocation exceeds 700B: {len(pi_msg.encode())}"
assert "Caller Fresh Note" in pi_msg, pi_msg

pt_in = json.dumps({
    "conversationId": "verify-conv-1",
    "workspacePaths": [fixture],
    "terminationReason": "NO_TOOL_CALL",
    "continuationActive": False,
})
pt_out = subprocess.check_output([bin_path, "post-turn"], input=pt_in, text=True).strip()
assert pt_out == "{}", f"post-turn must always return {{}}, got: {pt_out}"
print(f"session-start={len(snap.encode())}B (fresh-first); pre-invocation={len(pi_msg.encode())}B; post-turn={{}}")
PYEOF

# 6. Multi-client setup --dry-run across all 17 targets (ensuring zero crashes and no plugin_cli_shims leak)
run_check "setup_dry_run" env \
  PATH="/tmp/fake-shims/plugin_cli_shims:${CLEAN_PATH}" \
  python3 - "$BIN" "$FAKE_HOME" <<'PYEOF'
import subprocess
import sys

bin_path, fake_home = sys.argv[1], sys.argv[2]
clients = [
    "antigravity", "antigravity-mcp", "claude-code", "codex", "cursor",
    "vscode", "claude-desktop", "windsurf", "zed", "workbuddy", "codebuddy",
    "trae", "qoder", "lingma", "kiro", "cline", "roo-code",
]
cmd = [bin_path, "setup", "--dry-run", "--home", fake_home]
for c in clients:
    cmd.extend(["--client", c])
out = subprocess.check_output(cmd, text=True)
assert "antigravity" in out.lower() and "cursor" in out.lower(), out
assert "plugin_cli_shims" not in out, f"ephemeral shim path leaked: {out}"
snippet = subprocess.check_output([bin_path, "setup", "--print", "cursor"], text=True)
assert "plugin_cli_shims" not in snippet, snippet
print(f"{len(clients)} clients setup --dry-run ok; no plugin_cli_shims leak")
PYEOF

echo ""
echo "=== OMP Toolkit Release Verification Evidence (TSV) ==="
cat "$EVIDENCE_TSV"

if [ "$FAILED" -ne 0 ]; then
  echo ""
  echo "RESULT: FAILED" >&2
  exit 1
fi
echo ""
echo "RESULT: ALL CHECKS PASSED"
