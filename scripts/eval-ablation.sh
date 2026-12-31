#!/usr/bin/env bash
# Offline Ablation & Real Transcript Audit Harness for omp-toolkit ("Measure Before Promote").
#
# Modes:
#   --baseline             (default) Context byte tax + synthetic Baseline vs Treatment ablation
#   --transcripts [DIR]    Read-only audit of local Antigravity transcript.jsonl files
#   --all [DIR]            Run both baseline/ablation and transcript audit
#   --bin <PATH>           Path to omp-toolkit binary (default: target/debug/omp-toolkit)
#
# Zero external network calls; emits formula-injection-safe TSV tables.

set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

RUN_BASELINE=0
RUN_TRANSCRIPTS=0
TRANSCRIPTS_DIR="${HOME}/.gemini/antigravity/brain"
BIN_PATH="${ROOT_DIR}/target/debug/omp-toolkit"
MAX_CONVS=30

while [ $# -gt 0 ]; do
  case "$1" in
    --baseline)
      RUN_BASELINE=1
      shift
      ;;
    --transcripts)
      RUN_TRANSCRIPTS=1
      if [ $# -ge 2 ] && [[ "$2" != --* ]]; then
        TRANSCRIPTS_DIR="$2"
        shift 2
      else
        shift
      fi
      ;;
    --all)
      RUN_BASELINE=1
      RUN_TRANSCRIPTS=1
      if [ $# -ge 2 ] && [[ "$2" != --* ]]; then
        TRANSCRIPTS_DIR="$2"
        shift 2
      else
        shift
      fi
      ;;
    --bin)
      BIN_PATH="$2"
      shift 2
      ;;
    --max-convs)
      MAX_CONVS="$2"
      shift 2
      ;;
    -h|--help)
      echo "Usage: $0 [--baseline] [--transcripts [DIR]] [--all [DIR]] [--bin PATH] [--max-convs N]"
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      exit 2
      ;;
  esac
done

if [ "$RUN_BASELINE" -eq 0 ] && [ "$RUN_TRANSCRIPTS" -eq 0 ]; then
  RUN_BASELINE=1
fi

TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/omp-eval.XXXXXX")"
cleanup() {
  rm -rf "$TMP_DIR"
}
trap cleanup EXIT

if [ "$RUN_BASELINE" -eq 1 ]; then
  if [ ! -x "$BIN_PATH" ]; then
    echo "Building omp-toolkit binary (${BIN_PATH})..." >&2
    env PATH="/usr/bin:/bin:${HOME}/.cargo/bin:${PATH:-}" cargo build --bin omp-toolkit --quiet
  fi

  python3 - "$BIN_PATH" "$TMP_DIR" <<'PYEOF'
import json
import os
import signal
import sqlite3
import subprocess
import sys
import time

bin_path, tmp_dir = sys.argv[1], sys.argv[2]

def tsv_cell(val):
    s = str(val).replace("\t", " ").replace("\r", " ").replace("\n", " ")
    if s.startswith(("=", "+", "-", "@")):
        s = "'" + s
    return s

def emit_row(rows, *cols):
    rows.append("\t".join(tsv_cell(c) for c in cols))

class McpClient:
    def __init__(self, binary, env):
        self.proc = subprocess.Popen(
            [binary, "mcp"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            bufsize=1,
            env=env,
        )
        self.seq = 0
        self.send("initialize", {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "eval-ablation", "version": "1.0"},
        })
        self.proc.stdin.write(json.dumps({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
        }) + "\n")
        self.proc.stdin.flush()

    def send(self, method, params=None):
        self.seq += 1
        req = {"jsonrpc": "2.0", "id": self.seq, "method": method}
        if params is not None:
            req["params"] = params
        self.proc.stdin.write(json.dumps(req) + "\n")
        self.proc.stdin.flush()
        while True:
            line = self.proc.stdout.readline()
            if not line:
                stderr_txt = self.proc.stderr.read()
                raise RuntimeError(f"MCP EOF on {method}: {stderr_txt}")
            msg = json.loads(line)
            if msg.get("id") == self.seq:
                if "error" in msg:
                    raise RuntimeError(f"MCP error on {method}: {msg['error']}")
                return msg["result"]

    def call_tool(self, name, args):
        res = self.send("tools/call", {"name": name, "arguments": args})
        text = res["content"][0]["text"]
        if res.get("isError"):
            raise RuntimeError(f"tool {name} error: {text}")
        return text

    def close(self):
        try:
            self.proc.send_signal(signal.SIGTERM)
            self.proc.wait(timeout=3)
        except Exception:
            self.proc.kill()

# Detect if post-turn subcommand is available (Stage C)
help_out = subprocess.check_output([bin_path, "--help"], text=True)
has_post_turn = "post-turn" in help_out

# Build isolated fixture repo
fixture = os.path.realpath(os.path.join(tmp_dir, "fixture"))
os.makedirs(os.path.join(fixture, "src"), exist_ok=True)
with open(os.path.join(fixture, "Cargo.toml"), "w") as f:
    f.write('[package]\nname = "ablation_fixture"\nversion = "0.1.0"\nedition = "2024"\n')
with open(os.path.join(fixture, "src", "alpha_calc.rs"), "w") as f:
    f.write("pub fn compute_tax(amount: i32) -> i32 {\n    amount * 2\n}\n")
with open(os.path.join(fixture, "src", "beta_calc.rs"), "w") as f:
    f.write("pub fn compute_tax(amount: i32) -> i32 {\n    amount * 2\n}\n")
with open(os.path.join(fixture, "src", "shared.rs"), "w") as f:
    f.write("pub fn tax_rate() -> i32 {\n    5\n}\n")

git_env = dict(os.environ)
git_env.update({
    "GIT_AUTHOR_NAME": "Eval",
    "GIT_AUTHOR_EMAIL": "eval@example.com",
    "GIT_COMMITTER_NAME": "Eval",
    "GIT_COMMITTER_EMAIL": "eval@example.com",
})
subprocess.check_call(["git", "-C", fixture, "init", "-q"], env=git_env)
subprocess.check_call(["git", "-C", fixture, "add", "."], env=git_env)
subprocess.check_call(["git", "-C", fixture, "commit", "-q", "-m", "init"], env=git_env)

# 1. Context Byte Tax
tax_rows = ["metric\tbytes\tbudget\tstatus\tdetail"]
snippet = subprocess.check_output([bin_path, "setup", "--print", "antigravity"], text=True)
marker = "# ~/.gemini/config/plugins/omp-toolkit/rules/AGENTS.md\n"
idx_marker = snippet.find(marker)
rules_md = snippet[idx_marker + len(marker):] if idx_marker != -1 else ""
rules_bytes = len(rules_md.encode("utf-8"))
emit_row(tax_rows, "rules_agents_md", rules_bytes, 2600, "PASS" if rules_bytes <= 2600 else "FAIL", "Antigravity plugin rules/AGENTS.md")

base_env = dict(os.environ)
base_env["OMP_MEMORY_DB"] = os.path.join(tmp_dir, "base.sqlite")
base_env["OMP_INDEX_DIR"] = os.path.join(tmp_dir, "base_idx")
base_env["OMP_HOOK_STATE_DIR"] = os.path.join(tmp_dir, "base_hooks")
base_env["OMP_DISABLE_AUTO_EXPERIENCE"] = "1"

treat_env = dict(os.environ)
treat_env["OMP_MEMORY_DB"] = os.path.join(tmp_dir, "treat.sqlite")
treat_env["OMP_INDEX_DIR"] = os.path.join(tmp_dir, "treat_idx")
treat_env["OMP_HOOK_STATE_DIR"] = os.path.join(tmp_dir, "treat_hooks")
treat_env.pop("OMP_DISABLE_AUTO_EXPERIENCE", None)

eager_names = {"repo_index", "smart_read", "code_summary", "batch_edit", "lsp", "shell", "memory"}
base_mcp = McpClient(bin_path, base_env)
try:
    tools_list = base_mcp.send("tools/list")["tools"]
    eager_tools = [t for t in tools_list if t["name"] in eager_names]
    eager_bytes = sum(len(json.dumps(t, separators=(",", ":")).encode("utf-8")) for t in eager_tools)
    emit_row(
        tax_rows,
        "eager_7_schemas",
        eager_bytes,
        14500,
        "PASS" if len(tools_list) == 14 and eager_bytes <= 14500 else "FAIL",
        f"total_tools={len(tools_list)} eager={len(eager_tools)}",
    )

    # Seed one manual memory for PreInvocation measurement
    base_mcp.call_tool("memory", {
        "action": "retain",
        "root": fixture,
        "title": "Tax Calculation Invariant",
        "content": "compute_tax uses integer math to avoid float drift.",
        "kind": "convention",
        "files": ["src/alpha_calc.rs"],
    })
finally:
    base_mcp.close()

ss_in = json.dumps({"workspacePaths": [fixture], "cwd": fixture})
ss_base = json.loads(subprocess.check_output([bin_path, "session-start"], input=ss_in, text=True, env=base_env))
ss_base_bytes = len(ss_base["injectSteps"][0]["systemMessage"]["systemMessage"].encode("utf-8"))
emit_row(tax_rows, "session_start_baseline", ss_base_bytes, 2400, "PASS" if ss_base_bytes <= 2400 else "FAIL", "fixture snapshot (auto-exp disabled)")

pi_in = json.dumps({
    "conversationId": "eval-pi-1",
    "workspacePaths": [fixture],
    "lastUserInput": "check compute_tax Tax Calculation Invariant",
})
pi_out = json.loads(subprocess.check_output([bin_path, "pre-invocation"], input=pi_in, text=True, env=base_env))
pi_bytes = len(pi_out["injectSteps"][0]["systemMessage"]["systemMessage"].encode("utf-8")) if pi_out.get("injectSteps") else 0
emit_row(tax_rows, "pre_invocation", pi_bytes, 700, "PASS" if 0 < pi_bytes <= 700 else "FAIL", "auto-recall on matching prompt")

# 2. Synthetic Ablation (Baseline vs Treatment)
ablation_rows = ["scenario\tbaseline\ttreatment\tdelta\tstatus"]
failed = False

if not has_post_turn:
    emit_row(tax_rows, "post_turn_hook", 0, 2, "PENDING", "Stage C post-turn not yet built")
    emit_row(ablation_rows, "shell_fail_fix_hint", "no_hint", "PENDING", "n/a", "PENDING")
    emit_row(ablation_rows, "co_edit_search_rank", "rank=2(MRR=0.50)", "PENDING", "n/a", "PENDING")
    emit_row(ablation_rows, "roi_low_roi_demote", "n/a", "PENDING", "n/a", "PENDING")
else:
    # Scenario 1: Shell fail -> fix recovery
    def run_shell_scenario(env):
        c = McpClient(bin_path, env)
        try:
            f1 = json.loads(c.call_tool("shell", {"root": fixture, "command": "git status --bogus-eval-flag"}))
            s1 = json.loads(c.call_tool("shell", {"root": fixture, "command": "git status --short"}))
            f2 = json.loads(c.call_tool("shell", {"root": fixture, "command": "git status --bogus-eval-flag"}))
            s2 = json.loads(c.call_tool("shell", {"root": fixture, "command": "git status --short"}))
            stats = json.loads(c.call_tool("memory", {"root": fixture, "action": "stats"}))
            return f1, s1, f2, s2, stats
        finally:
            c.close()

    _, _, bf2, _, bstats = run_shell_scenario(base_env)
    _, _, tf2, _, tstats = run_shell_scenario(treat_env)
    b_hint = "experience_hint" in bf2
    t_hint = "experience_hint" in tf2
    ss_treat = json.loads(subprocess.check_output([bin_path, "session-start"], input=ss_in, text=True, env=treat_env))
    ss_treat_msg = ss_treat["injectSteps"][0]["systemMessage"]["systemMessage"]
    ss_treat_bytes = len(ss_treat_msg.encode("utf-8"))
    has_verified_line = "Verified:" in ss_treat_msg
    emit_row(
        tax_rows,
        "session_start_treatment",
        ss_treat_bytes,
        2400,
        "PASS" if ss_treat_bytes <= 2400 and has_verified_line else "FAIL",
        f"delta={ss_treat_bytes - ss_base_bytes}B verified_line={has_verified_line}",
    )
    ok_s1 = (not b_hint) and t_hint and has_verified_line and (tstats.get("auto_memories", 0) >= 1) and (tstats.get("total_useful_hits", 0) >= 1)
    if not ok_s1:
        failed = True
    emit_row(
        ablation_rows,
        "shell_fail_fix_hint",
        f"hint={b_hint} auto={bstats.get('auto_memories', 0)}",
        f"hint={t_hint} auto={tstats.get('auto_memories', 0)} useful={tstats.get('total_useful_hits', 0)} ss_verified={has_verified_line}",
        "eliminates repeat retry",
        "PASS" if ok_s1 else "FAIL",
    )

    # Scenario 2: Co-edit silent ranking prior + blast_radius co_edited_files
    tc = McpClient(bin_path, treat_env)
    try:
        # 2 co-edit batches on beta_calc.rs + shared.rs so weight >= 2.0
        for step in (1, 2):
            tc.call_tool("batch_edit", {
                "root": fixture,
                "edits": [
                    {"path": "src/beta_calc.rs", "hunks": [{"target": f"amount * {step + 1}", "replacement": f"amount * {step + 2}"}]},
                    {"path": "src/shared.rs", "hunks": [{"target": f"    {step + 4}", "replacement": f"    {step + 5}"}]},
                ],
            })
        t_search_raw = tc.call_tool("repo_index", {"root": fixture, "action": "search", "query": "compute_tax"})
        t_blast = json.loads(tc.call_tool("repo_index", {"root": fixture, "action": "blast_radius", "focus_files": ["src/shared.rs"]}))
    finally:
        tc.close()

    # Baseline reads the exact same modified repo with auto-experience disabled
    bc = McpClient(bin_path, base_env)
    try:
        b_search_raw = bc.call_tool("repo_index", {"root": fixture, "action": "search", "query": "compute_tax"})
        b_blast = json.loads(bc.call_tool("repo_index", {"root": fixture, "action": "blast_radius", "focus_files": ["src/shared.rs"]}))
    finally:
        bc.close()

    def beta_rank(raw_json):
        hits = json.loads(raw_json).get("hits", [])
        for idx, h in enumerate(hits, 1):
            if h.get("file") == "src/beta_calc.rs":
                return idx
        return 99

    b_rank = beta_rank(b_search_raw)
    t_rank = beta_rank(t_search_raw)
    b_mrr = round(1.0 / b_rank, 2)
    t_mrr = round(1.0 / t_rank, 2)
    t_coedit_hit = any(x["file"] == "src/beta_calc.rs" for x in t_blast.get("co_edited_files", []))
    b_coedit_hit = "co_edited_files" in b_blast
    bytes_delta = len(t_search_raw.encode("utf-8")) - len(b_search_raw.encode("utf-8"))
    ok_s2 = (t_rank == 1) and (b_rank > t_rank) and t_coedit_hit and (not b_coedit_hit)
    if not ok_s2:
        failed = True
    emit_row(
        ablation_rows,
        "co_edit_search_rank",
        f"rank={b_rank}(MRR={b_mrr}) blast_coedit={b_coedit_hit}",
        f"rank={t_rank}(MRR={t_mrr}) blast_coedit={t_coedit_hit} search_bytes_delta={bytes_delta}",
        f"MRR +{round(t_mrr - b_mrr, 2)} (0 extra fields)",
        "PASS" if ok_s2 else "FAIL",
    )

    # Scenario 3: ROI self-pruning via post-turn Stop hook + memory(audit)
    conn = sqlite3.connect(treat_env["OMP_MEMORY_DB"])
    now_ts = int(time.time())
    conn.execute(
        """INSERT INTO memories
           (bank, root_path, title, content, kind, tags, files_json, file_hashes_json,
            importance, created_at, updated_at, access_count, last_accessed_at,
            source, injected_count, useful_count)
           SELECT bank, root_path, 'Noisy Auto Rule', 'Never clicked auto note.', 'workflow',
                  '["auto-exp"]', '[]', '{}', 0.80, ?, ?, 0, ?, 'auto', 12, 0
           FROM memories LIMIT 1""",
        (now_ts, now_ts, now_ts),
    )
    conn.commit()
    conn.close()

    pt_in = json.dumps({
        "conversationId": "eval-pt-1",
        "workspacePaths": [fixture],
        "cwd": fixture,
        "terminationReason": "NO_TOOL_CALL",
        "continuationActive": False,
    })
    t0 = time.monotonic()
    pt_out = subprocess.check_output([bin_path, "post-turn"], input=pt_in, text=True, env=treat_env).strip()
    pt_ms = int((time.monotonic() - t0) * 1000)
    emit_row(
        tax_rows,
        "post_turn_hook",
        len(pt_out.encode("utf-8")),
        2,
        "PASS" if pt_out == "{}" and pt_ms <= 250 else "FAIL",
        f"latency={pt_ms}ms (0 LLM turns)",
    )

    tc2 = McpClient(bin_path, treat_env)
    try:
        audit = json.loads(tc2.call_tool("memory", {"root": fixture, "action": "audit"}))
    finally:
        tc2.close()
    low_roi_list = audit.get("low_roi", [])
    noisy = [x for x in low_roi_list if x.get("title") == "Noisy Auto Rule"]
    demoted_ok = bool(noisy) and noisy[0].get("importance", 1.0) <= 0.35
    ok_s3 = (pt_out == "{}") and demoted_ok
    if not ok_s3:
        failed = True
    emit_row(
        ablation_rows,
        "roi_low_roi_demote",
        "importance=0.80 injected=12 useful=0",
        f"low_roi_flagged={bool(noisy)} importance={noisy[0].get('importance') if noisy else 'n/a'} post_turn={pt_out}({pt_ms}ms)",
        "auto-demoted to 0.35",
        "PASS" if ok_s3 else "FAIL",
    )

print("=== OMP Toolkit Context Byte Tax (TSV) ===")
print("\n".join(tax_rows))
print("")
print("=== OMP Toolkit Ablation Benchmark: Baseline vs Treatment (TSV) ===")
print("\n".join(ablation_rows))

if failed or any("\tFAIL\t" in r for r in tax_rows[1:]):
    sys.exit(1)
PYEOF
fi

if [ "$RUN_TRANSCRIPTS" -eq 1 ]; then
  python3 - "$TRANSCRIPTS_DIR" "$MAX_CONVS" <<'PYEOF'
import collections
import glob
import json
import os
import sys

root_dir = sys.argv[1]
max_convs = int(sys.argv[2])

def tsv_cell(val):
    s = str(val).replace("\t", " ").replace("\r", " ").replace("\n", " ")
    if s.startswith(("=", "+", "-", "@")):
        s = "'" + s
    return s

def parse_arg_str(val):
    if isinstance(val, str):
        s = val.strip()
        if len(s) >= 2 and s[0] == '"' and s[-1] == '"':
            try:
                return json.loads(s)
            except Exception:
                return s.strip('"')
        return s
    return None

paths = glob.glob(os.path.join(root_dir, "*", ".system_generated", "logs", "transcript.jsonl"))
paths.sort(key=lambda p: os.path.getmtime(p), reverse=True)
paths = paths[:max_convs]

total_steps = 0
total_input = 0
total_cache = 0
total_output = 0
spill_events = 0
error_steps = 0
repeated_reads = 0
consecutive_retries = 0
tool_counts = collections.Counter()

for p in paths:
    seen_reads = collections.Counter()
    prev_tool = None
    prev_had_error = False
    try:
        with open(p, "r", encoding="utf-8", errors="replace") as f:
            for line in f:
                line = line.strip()
                if not line:
                    continue
                try:
                    rec = json.loads(line)
                except Exception:
                    continue
                total_steps += 1
                total_input += int(rec.get("input_tokens") or 0)
                total_cache += int(rec.get("cache_read_tokens") or 0)
                total_output += int(rec.get("output_tokens") or 0)
                content = rec.get("content") or ""
                if isinstance(content, str):
                    if "spill_path" in content or "spills/" in content:
                        spill_events += 1
                    is_err = (
                        '"exit_code": 1' in content
                        or '"exit_code": 2' in content
                        or '"exit_code": 101' in content
                        or "isError" in content
                        or "error[" in content
                    )
                else:
                    is_err = False
                if is_err:
                    error_steps += 1

                tcs = rec.get("tool_calls") or []
                for tc in tcs:
                    if not isinstance(tc, dict):
                        continue
                    name = tc.get("name") or "unknown"
                    tool_counts[name] += 1
                    if prev_had_error and prev_tool == name:
                        consecutive_retries += 1
                    prev_tool = name
                    args = tc.get("args") or {}
                    if isinstance(args, dict) and name in ("read_file", "mcp_omp-toolkit_omp_smart_read"):
                        fpath = parse_arg_str(args.get("file") or args.get("Path"))
                        if fpath:
                            seen_reads[fpath] += 1
                            if seen_reads[fpath] > 1:
                                repeated_reads += 1
                prev_had_error = is_err
    except OSError:
        continue

total_prompt = total_input + total_cache
cache_ratio = round((total_cache / total_prompt) * 100.0, 1) if total_prompt > 0 else 0.0
top_tools = ", ".join(f"{k}:{v}" for k, v in tool_counts.most_common(8)) or "none"

print("")
print("=== Local Antigravity Transcript Audit (TSV) ===")
print("metric\tvalue")
for k, v in [
    ("conversations_scanned", len(paths)),
    ("total_steps", total_steps),
    ("total_input_tokens", total_input),
    ("total_cache_read_tokens", total_cache),
    ("cache_hit_ratio_pct", cache_ratio),
    ("total_output_tokens", total_output),
    ("spill_events", spill_events),
    ("error_steps", error_steps),
    ("repeated_read_files", repeated_reads),
    ("consecutive_tool_retries", consecutive_retries),
    ("top_tools", top_tools),
]:
    print(f"{tsv_cell(k)}\t{tsv_cell(v)}")
PYEOF
fi
