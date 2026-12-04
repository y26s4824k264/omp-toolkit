import ast
import asyncio
import io
import json
import os
import socket
import sys
import traceback

# Duplicate real stdout FD before any user code can write to sys.stdout.
_PROTO_FD = os.dup(1)
_PROTO_OUT = os.fdopen(_PROTO_FD, "w", encoding="utf-8", buffering=1)
_BRIDGE_ADDR = os.environ.get("OMP_BRIDGE_ADDR", "")
_BRIDGE_TOKEN = os.environ.get("OMP_BRIDGE_TOKEN", "")
_ROOT = os.environ.get("OMP_ROOT", os.getcwd())


def _bridge_call(method, params=None):
    if not _BRIDGE_ADDR:
        raise RuntimeError("omp bridge is not configured")
    host, port_s = _BRIDGE_ADDR.rsplit(":", 1)
    req = {
        "token": _BRIDGE_TOKEN,
        "root": _ROOT,
        "method": method,
        "params": params or {},
    }
    payload = (json.dumps(req, ensure_ascii=False) + "\n").encode("utf-8")
    with socket.create_connection((host, int(port_s)), timeout=120) as sock:
        sock.sendall(payload)
        sock.shutdown(socket.SHUT_WR)
        chunks = []
        while True:
            data = sock.recv(65536)
            if not data:
                break
            chunks.append(data)
    raw = b"".join(chunks).decode("utf-8", errors="replace").strip()
    if not raw:
        raise RuntimeError(f"empty bridge response for {method}")
    resp = json.loads(raw.splitlines()[0])
    if not resp.get("ok"):
        raise RuntimeError(resp.get("error", f"omp.{method} failed"))
    return resp.get("result")


class _OmpBridge:
    def outline(self, file, include_imports=False, types=None, lang=None):
        p = {"file": file, "include_imports": include_imports}
        if types is not None:
            p["types"] = list(types)
        if lang is not None:
            p["lang"] = lang
        return _bridge_call("outline", p)

    def summary(
        self,
        file,
        unfold_until_lines=None,
        unfold_limit_lines=None,
        block_line=None,
        compact=True,
        lang=None,
    ):
        p = {"file": file, "compact": compact}
        if unfold_until_lines is not None:
            p["unfold_until_lines"] = unfold_until_lines
        if unfold_limit_lines is not None:
            p["unfold_limit_lines"] = unfold_limit_lines
        if block_line is not None:
            p["block_line"] = block_line
        if lang is not None:
            p["lang"] = lang
        return _bridge_call("summary", p)

    def ast_grep(
        self,
        patterns,
        path=None,
        include=None,
        exclude=None,
        lang=None,
        limit=30,
        offset=0,
        strictness=None,
        selector=None,
    ):
        if isinstance(patterns, str):
            patterns = [patterns]
        p = {"patterns": list(patterns), "limit": limit, "offset": offset}
        if path is not None:
            p["path"] = path
        if include is not None:
            p["include"] = include
        if exclude is not None:
            p["exclude"] = list(exclude)
        if lang is not None:
            p["lang"] = lang
        if strictness is not None:
            p["strictness"] = strictness
        if selector is not None:
            p["selector"] = selector
        return _bridge_call("ast_grep", p)

    def ast_edit(
        self,
        rules,
        apply=False,
        path=None,
        include=None,
        exclude=None,
        lang=None,
        strictness=None,
        selector=None,
    ):
        p = {"rules": rules, "apply": apply}
        if path is not None:
            p["path"] = path
        if include is not None:
            p["include"] = include
        if exclude is not None:
            p["exclude"] = list(exclude)
        if lang is not None:
            p["lang"] = lang
        if strictness is not None:
            p["strictness"] = strictness
        if selector is not None:
            p["selector"] = selector
        return _bridge_call("ast_edit", p)

    def lsp(
        self,
        action,
        file=None,
        files=None,
        line=None,
        column=None,
        symbol=None,
        query=None,
        new_name=None,
        apply=False,
        timeout_sec=None,
    ):
        p = {"action": action, "apply": apply}
        if file is not None:
            p["file"] = file
        if files is not None:
            p["files"] = list(files)
        if line is not None:
            p["line"] = line
        if column is not None:
            p["column"] = column
        if symbol is not None:
            p["symbol"] = symbol
        if query is not None:
            p["query"] = query
        if new_name is not None:
            p["new_name"] = new_name
        if timeout_sec is not None:
            p["timeout_sec"] = timeout_sec
        return _bridge_call("lsp", p)

    def shell(
        self,
        command=None,
        commands=None,
        session_id="eval",
        cwd=None,
        env=None,
        timeout_sec=60,
        minimize=True,
        max_bytes=None,
        allow_destructive=False,
        track_changes=False,
    ):
        p = {
            "session_id": session_id,
            "timeout_sec": timeout_sec,
            "minimize": minimize,
            "allow_destructive": allow_destructive,
            "track_changes": track_changes,
        }
        if command is not None:
            p["command"] = command
        if commands is not None:
            p["commands"] = commands
        if cwd is not None:
            p["cwd"] = cwd
        if env is not None:
            p["env"] = dict(env)
        if max_bytes is not None:
            p["max_bytes"] = max_bytes
        return _bridge_call("shell", p)

    def batch_edit(
        self,
        edits,
        dry_run=False,
        best_effort=False,
        diff=None,
        verify=None,
        verify_timeout_sec=None,
    ):
        p = {
            "edits": list(edits),
            "dry_run": dry_run,
            "best_effort": best_effort,
        }
        if diff is not None:
            p["diff"] = diff
        if verify is not None:
            p["verify"] = verify
        if verify_timeout_sec is not None:
            p["verify_timeout_sec"] = verify_timeout_sec
        return _bridge_call("batch_edit", p)

    def git_conflicts(
        self,
        action="scan",
        file=None,
        include=None,
        exclude=None,
        hidden=None,
        max_conflicts=None,
        index=None,
        all=None,
        choice=None,
        custom_text=None,
        resolutions=None,
        apply=False,
    ):
        p = {"action": action, "apply": apply}
        if file is not None:
            p["file"] = file
        if include is not None:
            p["include"] = include
        if exclude is not None:
            p["exclude"] = list(exclude)
        if hidden is not None:
            p["hidden"] = hidden
        if max_conflicts is not None:
            p["max_conflicts"] = max_conflicts
        if index is not None:
            p["index"] = index
        if all is not None:
            p["all"] = all
        if choice is not None:
            p["choice"] = choice
        if custom_text is not None:
            p["custom_text"] = custom_text
        if resolutions is not None:
            p["resolutions"] = list(resolutions)
        return _bridge_call("git_conflicts", p)

    def read(self, file, start_line=None, end_line=None):
        p = {"file": file}
        if start_line is not None:
            p["start_line"] = start_line
        if end_line is not None:
            p["end_line"] = end_line
        return _bridge_call("read", p)

    def minimize(self, command, output, exit_code=0):
        return _bridge_call(
            "minimize",
            {"command": command, "output": output, "exit_code": exit_code},
        )

    def repo_index(self, action="map", **kwargs):
        p = {"action": action}
        p.update({k: v for k, v in kwargs.items() if v is not None})
        return _bridge_call("repo_index", p)

    def smart_read(self, file=None, **kwargs):
        p = {}
        if file is not None:
            p["file"] = file
        p.update({k: v for k, v in kwargs.items() if v is not None})
        return _bridge_call("smart_read", p)

    def memory(self, action="recall", **kwargs):
        p = {"action": action}
        p.update({k: v for k, v in kwargs.items() if v is not None})
        return _bridge_call("memory", p)

    def web_read(self, url=None, html=None, **kwargs):
        p = {}
        if url is not None:
            p["url"] = url
        if html is not None:
            p["html"] = html
        p.update({k: v for k, v in kwargs.items() if v is not None})
        return _bridge_call("web_read", p)


def _rss_mb():
    try:
        import resource

        rss = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss
        if sys.platform == "darwin":
            return round(rss / (1024 * 1024), 1)
        return round(rss / 1024, 1)
    except Exception:
        return 0.0


def _send(obj):
    _PROTO_OUT.write(json.dumps(obj, ensure_ascii=False) + "\n")
    _PROTO_OUT.flush()


_LOOP = asyncio.new_event_loop()
asyncio.set_event_loop(_LOOP)

_NS = {
    "__name__": "__main__",
    "__builtins__": __builtins__,
    "ROOT": _ROOT,
    "omp": _OmpBridge(),
}

_ALLOW_TLA = getattr(ast, "PyCF_ALLOW_TOP_LEVEL_AWAIT", 0)


def _exec_cell(code):
    tree = ast.parse(code, "<eval>", "exec")
    last_expr = None
    if tree.body and isinstance(tree.body[-1], ast.Expr):
        last_expr = tree.body.pop()

    if tree.body:
        compiled = compile(tree, "<eval>", "exec", flags=_ALLOW_TLA)
        res = eval(compiled, _NS, _NS)
        if asyncio.iscoroutine(res):
            _LOOP.run_until_complete(res)

    if last_expr is not None:
        expr_mod = ast.Expression(body=last_expr.value)
        ast.fix_missing_locations(expr_mod)
        compiled_expr = compile(expr_mod, "<eval>", "eval", flags=_ALLOW_TLA)
        val = eval(compiled_expr, _NS, _NS)
        if asyncio.iscoroutine(val):
            val = _LOOP.run_until_complete(val)
        return val
    return None


def main():
    _send({"ready": True})
    for raw_line in sys.stdin:
        line = raw_line.strip()
        if not line:
            continue
        try:
            req = json.loads(line)
        except Exception as exc:
            _send({"ok": False, "stdout": "", "stderr": "", "value": None, "error": f"bad request: {exc}", "rss_mb": _rss_mb()})
            continue

        code = req.get("code", "")
        out_buf = io.StringIO()
        err_buf = io.StringIO()
        old_out, old_err = sys.stdout, sys.stderr
        sys.stdout, sys.stderr = out_buf, err_buf
        try:
            val = _exec_cell(code)
            val_repr = None if val is None else repr(val)
            _send(
                {
                    "ok": True,
                    "stdout": out_buf.getvalue(),
                    "stderr": err_buf.getvalue(),
                    "value": val_repr,
                    "error": None,
                    "rss_mb": _rss_mb(),
                }
            )
        except BaseException:
            _send(
                {
                    "ok": False,
                    "stdout": out_buf.getvalue(),
                    "stderr": err_buf.getvalue(),
                    "value": None,
                    "error": traceback.format_exc(),
                    "rss_mb": _rss_mb(),
                }
            )
        finally:
            sys.stdout, sys.stderr = old_out, old_err


if __name__ == "__main__":
    main()
