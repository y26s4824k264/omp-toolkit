import net from "node:net";
import readline from "node:readline";
import util from "node:util";
import vm from "node:vm";

const origStdoutWrite = process.stdout.write.bind(process.stdout);
const origStderrWrite = process.stderr.write.bind(process.stderr);
const BRIDGE_ADDR = process.env.OMP_BRIDGE_ADDR || "";
const BRIDGE_TOKEN = process.env.OMP_BRIDGE_TOKEN || "";
const ROOT = process.env.OMP_ROOT || process.cwd();

function sendProto(obj) {
  origStdoutWrite(JSON.stringify(obj) + "\n");
}

function bridgeCall(method, params = {}) {
  return new Promise((resolve, reject) => {
    if (!BRIDGE_ADDR) {
      reject(new Error("omp bridge is not configured"));
      return;
    }
    const idx = BRIDGE_ADDR.lastIndexOf(":");
    const host = BRIDGE_ADDR.slice(0, idx);
    const port = Number(BRIDGE_ADDR.slice(idx + 1));
    const sock = net.createConnection({ host, port });
    const chunks = [];
    sock.setTimeout(120000);
    sock.on("timeout", () => {
      sock.destroy(new Error(`omp.${method} bridge timeout`));
    });
    sock.on("error", reject);
    sock.on("data", (buf) => chunks.push(buf));
    sock.on("end", () => {
      try {
        const raw = Buffer.concat(chunks).toString("utf8").trim();
        if (!raw) {
          reject(new Error(`empty bridge response for ${method}`));
          return;
        }
        const firstLine = raw.split(/\r?\n/, 1)[0];
        const resp = JSON.parse(firstLine);
        if (!resp.ok) {
          reject(new Error(resp.error || `omp.${method} failed`));
          return;
        }
        resolve(resp.result);
      } catch (err) {
        reject(err);
      }
    });
    const req = { token: BRIDGE_TOKEN, root: ROOT, method, params };
    sock.end(JSON.stringify(req) + "\n");
  });
}

const omp = {
  outline(file, opts = {}) {
    return bridgeCall("outline", { file, ...opts });
  },
  summary(file, opts = {}) {
    return bridgeCall("summary", { file, compact: true, ...opts });
  },
  ast_grep(patterns, opts = {}) {
    const list = Array.isArray(patterns) ? patterns : [patterns];
    return bridgeCall("ast_grep", { patterns: list, ...opts });
  },
  ast_edit(rules, opts = {}) {
    return bridgeCall("ast_edit", { rules, apply: false, ...opts });
  },
  batch_edit(edits, opts = {}) {
    return bridgeCall("batch_edit", { edits, ...opts });
  },
  git_conflicts(action = "scan", opts = {}) {
    return bridgeCall("git_conflicts", { action, ...opts });
  },
  lsp(action, opts = {}) {
    return bridgeCall("lsp", { action, ...opts });
  },
  shell(commandOrOpts, opts = {}) {
    if (typeof commandOrOpts === "string") {
      return bridgeCall("shell", { session_id: "eval", minimize: true, ...opts, command: commandOrOpts });
    }
    return bridgeCall("shell", { session_id: "eval", minimize: true, ...(commandOrOpts || {}) });
  },
  read(file, opts = {}) {
    return bridgeCall("read", { file, ...opts });
  },
  minimize(command, output, exit_code = 0) {
    return bridgeCall("minimize", { command, output, exit_code });
  },
  repo_index(action = "map", opts = {}) {
    return bridgeCall("repo_index", { action, ...opts });
  },
  smart_read(file, opts = {}) {
    if (file && typeof file === "object") {
      return bridgeCall("smart_read", { ...file });
    }
    return bridgeCall("smart_read", { ...(file !== undefined ? { file } : {}), ...opts });
  },
  memory(action = "recall", opts = {}) {
    return bridgeCall("memory", { action, ...opts });
  },
  web_read(urlOrOpts, opts = {}) {
    if (typeof urlOrOpts === "string") {
      return bridgeCall("web_read", { url: urlOrOpts, ...opts });
    }
    return bridgeCall("web_read", { ...(urlOrOpts || {}) });
  },
};

let cellStdout = "";
let cellStderr = "";

const cellConsole = {
  log: (...args) => { cellStdout += util.format(...args) + "\n"; },
  info: (...args) => { cellStdout += util.format(...args) + "\n"; },
  warn: (...args) => { cellStderr += util.format(...args) + "\n"; },
  error: (...args) => { cellStderr += util.format(...args) + "\n"; },
  dir: (obj) => { cellStdout += util.inspect(obj, { depth: 4 }) + "\n"; },
};

const sandbox = {
  console: cellConsole,
  ROOT,
  omp,
  Buffer,
  URL,
  URLSearchParams,
  TextEncoder,
  TextDecoder,
  setTimeout,
  clearTimeout,
  setInterval,
  clearInterval,
  fetch: globalThis.fetch,
  process,
};
sandbox.globalThis = sandbox;
const ctx = vm.createContext(sandbox);

function rssMb() {
  return Math.round((process.memoryUsage().rss / (1024 * 1024)) * 10) / 10;
}

// Lexical depth-0 top-level statement splitter for JS cells.
// Preserves strings, template literals (including `${...}`), and comments while
// avoiding regex rewrites inside nested blocks (`for`, `if`, functions).
function splitTopLevelStatements(code) {
  const stmts = [];
  let start = 0;
  let paren = 0;
  let brace = 0;
  let bracket = 0;
  let state = "code"; // code | sq | dq | tpl | line_comment | block_comment
  const tplBraceStack = [];

  const isContinuationEnd = (text) => {
    const t = text.trimEnd();
    if (!t) return true;
    if (/(?:=>|\|\||&&|\?\?|\+\+|--)$/.test(t)) return true;
    const ch = t[t.length - 1];
    return "=+-*/,.:?&|([{!".includes(ch);
  };

  const nextTokenInfo = (idx) => {
    let j = idx;
    while (j < code.length && (code[j] === " " || code[j] === "\t" || code[j] === "\r" || code[j] === "\n")) {
      j++;
    }
    const rest = code.slice(j);
    const ch = rest[0] || "";
    const wordMatch = /^([A-Za-z_$][\w$]*)/.exec(rest);
    return { ch, word: wordMatch ? wordMatch[1] : "" };
  };

  for (let i = 0; i < code.length; i++) {
    const ch = code[i];
    const next = code[i + 1] || "";

    if (state === "line_comment") {
      if (ch === "\n") state = "code";
      continue;
    }
    if (state === "block_comment") {
      if (ch === "*" && next === "/") {
        state = "code";
        i++;
      }
      continue;
    }
    if (state === "sq") {
      if (ch === "\\") { i++; continue; }
      if (ch === "'") state = "code";
      continue;
    }
    if (state === "dq") {
      if (ch === "\\") { i++; continue; }
      if (ch === "\"") state = "code";
      continue;
    }
    if (state === "tpl") {
      if (ch === "\\") { i++; continue; }
      if (ch === "`") { state = "code"; continue; }
      if (ch === "$" && next === "{") {
        tplBraceStack.push(brace);
        brace++;
        state = "code";
        i++;
      }
      continue;
    }

    // state === "code"
    if (ch === "/" && next === "/") { state = "line_comment"; i++; continue; }
    if (ch === "/" && next === "*") { state = "block_comment"; i++; continue; }
    if (ch === "'") { state = "sq"; continue; }
    if (ch === "\"") { state = "dq"; continue; }
    if (ch === "`") { state = "tpl"; continue; }

    if (ch === "(") { paren++; continue; }
    if (ch === ")") { paren = Math.max(0, paren - 1); continue; }
    if (ch === "[") { bracket++; continue; }
    if (ch === "]") { bracket = Math.max(0, bracket - 1); continue; }
    if (ch === "{") { brace++; continue; }
    if (ch === "}") {
      brace = Math.max(0, brace - 1);
      if (tplBraceStack.length > 0 && tplBraceStack[tplBraceStack.length - 1] === brace) {
        tplBraceStack.pop();
        state = "tpl";
      } else if (paren === 0 && brace === 0 && bracket === 0 && tplBraceStack.length === 0) {
        const piece = code.slice(start, i + 1);
        const body = stripLeadingComments(piece).body.trimStart();
        if (/^(?:for|if|while|switch|try|class|(?:async\s+)?function\*?)\b/.test(body)) {
          const { ch: nch, word } = nextTokenInfo(i + 1);
          const contNext =
            nch === "" ||
            nch === ";" ||
            ".?)]},:+-*/&|=(".includes(nch) ||
            word === "else" ||
            word === "catch" ||
            word === "finally";
          if (!contNext) {
            stmts.push(piece);
            start = i + 1;
          }
        }
      }
      continue;
    }

    if (paren === 0 && brace === 0 && bracket === 0 && tplBraceStack.length === 0) {
      if (ch === ";") {
        const piece = code.slice(start, i + 1);
        if (piece.trim()) stmts.push(piece);
        start = i + 1;
      } else if (ch === "\n") {
        const piece = code.slice(start, i);
        if (piece.trim() && !isContinuationEnd(piece)) {
          const { ch: nch, word } = nextTokenInfo(i + 1);
          const contNext =
            ".?)]},:+-*/&|".includes(nch) ||
            word === "else" ||
            word === "catch" ||
            word === "finally";
          if (!contNext) {
            stmts.push(piece);
            start = i + 1;
          }
        }
      }
    }
  }
  const tail = code.slice(start);
  if (tail.trim()) stmts.push(tail);
  return stmts;
}

function stripLeadingComments(s) {
  let i = 0;
  while (i < s.length) {
    while (i < s.length && /\s/.test(s[i])) i++;
    if (s[i] === "/" && s[i + 1] === "/") {
      i += 2;
      while (i < s.length && s[i] !== "\n") i++;
      continue;
    }
    if (s[i] === "/" && s[i + 1] === "*") {
      i += 2;
      while (i + 1 < s.length && !(s[i] === "*" && s[i + 1] === "/")) i++;
      i += 2;
      continue;
    }
    break;
  }
  return { prefix: s.slice(0, i), body: s.slice(i) };
}

function splitTopLevelCommas(inner) {
  const parts = [];
  let start = 0;
  let d = 0;
  let q = null;
  for (let i = 0; i < inner.length; i++) {
    const ch = inner[i];
    if (q) {
      if (ch === "\\") { i++; continue; }
      if (ch === q) q = null;
      continue;
    }
    if (ch === "'" || ch === "\"" || ch === "`") { q = ch; continue; }
    if (ch === "(" || ch === "[" || ch === "{") { d++; continue; }
    if (ch === ")" || ch === "]" || ch === "}") { d = Math.max(0, d - 1); continue; }
    if (ch === "," && d === 0) {
      parts.push(inner.slice(start, i));
      start = i + 1;
    }
  }
  parts.push(inner.slice(start));
  return parts;
}

function extractBindingNames(pattern) {
  const names = [];
  const trimmed = pattern.trim();
  if (!trimmed) return names;
  if (/^[A-Za-z_$][\w$]*$/.test(trimmed)) {
    names.push(trimmed);
    return names;
  }
  if (trimmed.startsWith("{") && trimmed.endsWith("}")) {
    for (const part of splitTopLevelCommas(trimmed.slice(1, -1))) {
      let item = part.trim();
      if (!item) continue;
      if (item.startsWith("...")) {
        names.push(...extractBindingNames(item.slice(3)));
        continue;
      }
      // Split top-level `key: target` vs shorthand `ident = default`
      let colonIdx = -1;
      let eqIdx = -1;
      let d = 0;
      let q = null;
      for (let i = 0; i < item.length; i++) {
        const ch = item[i];
        if (q) { if (ch === "\\") { i++; continue; } if (ch === q) q = null; continue; }
        if (ch === "'" || ch === "\"" || ch === "`") { q = ch; continue; }
        if (ch === "(" || ch === "[" || ch === "{") { d++; continue; }
        if (ch === ")" || ch === "]" || ch === "}") { d = Math.max(0, d - 1); continue; }
        if (d === 0 && ch === ":" && colonIdx === -1) { colonIdx = i; break; }
        if (d === 0 && ch === "=" && eqIdx === -1) { eqIdx = i; }
      }
      if (colonIdx !== -1) {
        let rhs = item.slice(colonIdx + 1).trim();
        // Strip top-level default `= ...`
        let rhsEq = -1;
        d = 0; q = null;
        for (let i = 0; i < rhs.length; i++) {
          const ch = rhs[i];
          if (q) { if (ch === "\\") { i++; continue; } if (ch === q) q = null; continue; }
          if (ch === "'" || ch === "\"" || ch === "`") { q = ch; continue; }
          if (ch === "(" || ch === "[" || ch === "{") { d++; continue; }
          if (ch === ")" || ch === "]" || ch === "}") { d = Math.max(0, d - 1); continue; }
          if (d === 0 && ch === "=") { rhsEq = i; break; }
        }
        if (rhsEq !== -1) rhs = rhs.slice(0, rhsEq).trim();
        names.push(...extractBindingNames(rhs));
      } else {
        const lhs = (eqIdx !== -1 ? item.slice(0, eqIdx) : item).trim();
        names.push(...extractBindingNames(lhs));
      }
    }
    return names;
  }
  if (trimmed.startsWith("[") && trimmed.endsWith("]")) {
    for (const part of splitTopLevelCommas(trimmed.slice(1, -1))) {
      let item = part.trim();
      if (!item) continue;
      if (item.startsWith("...")) item = item.slice(3).trim();
      let eqIdx = -1;
      let d = 0;
      let q = null;
      for (let i = 0; i < item.length; i++) {
        const ch = item[i];
        if (q) { if (ch === "\\") { i++; continue; } if (ch === q) q = null; continue; }
        if (ch === "'" || ch === "\"" || ch === "`") { q = ch; continue; }
        if (ch === "(" || ch === "[" || ch === "{") { d++; continue; }
        if (ch === ")" || ch === "]" || ch === "}") { d = Math.max(0, d - 1); continue; }
        if (d === 0 && ch === "=") { eqIdx = i; break; }
      }
      const lhs = (eqIdx !== -1 ? item.slice(0, eqIdx) : item).trim();
      names.push(...extractBindingNames(lhs));
    }
  }
  return names;
}

function findMatchingDelimiter(str, openIdx) {
  const open = str[openIdx];
  const close = open === "{" ? "}" : open === "[" ? "]" : ")";
  let depth = 0;
  let q = null;
  for (let i = openIdx; i < str.length; i++) {
    const ch = str[i];
    if (q) { if (ch === "\\") { i++; continue; } if (ch === q) q = null; continue; }
    if (ch === "'" || ch === "\"" || ch === "`") { q = ch; continue; }
    if (ch === open) depth++;
    else if (ch === close) {
      depth--;
      if (depth === 0) return i;
    }
  }
  return -1;
}

const NON_RETURN_KEYWORDS = new Set([
  "const", "let", "var", "function", "class", "if", "for", "while", "do",
  "switch", "try", "throw", "return", "import", "export", "break", "continue",
  "debugger", "with",
]);

function wrapAsyncCell(code) {
  const stmts = splitTopLevelStatements(code);
  if (stmts.length === 0) {
    return `(async () => {\n${code}\n})()`;
  }

  const out = [];
  for (let idx = 0; idx < stmts.length; idx++) {
    const isLast = idx === stmts.length - 1;
    const { prefix, body } = stripLeadingComments(stmts[idx]);
    const trimmed = body.trim();
    if (!trimmed) {
      out.push(stmts[idx]);
      continue;
    }

    // 1. Simple top-level `const|let|var ident = expr`
    const simpleDecl = /^(?:const|let|var)\s+([A-Za-z_$][\w$]*)\s*=([\s\S]*)$/.exec(trimmed);
    if (simpleDecl) {
      out.push(`${prefix}globalThis.${simpleDecl[1]} =${simpleDecl[2]}`);
      continue;
    }

    // 2. Top-level destructuring `const|let|var { ... } = ...` or `[ ... ] = ...`
    const destrHead = /^(?:const|let|var)\s*([{\[])/.exec(trimmed);
    if (destrHead) {
      const openIdx = trimmed.indexOf(destrHead[1]);
      const closeIdx = findMatchingDelimiter(trimmed, openIdx);
      if (closeIdx !== -1) {
        const pattern = trimmed.slice(openIdx, closeIdx + 1);
        const names = extractBindingNames(pattern);
        if (names.length > 0) {
          const stmtBody = trimmed.endsWith(";") ? trimmed : `${trimmed};`;
          const exports = names.map((n) => `globalThis.${n} = ${n};`).join(" ");
          out.push(`${prefix}${stmtBody} ${exports}`);
          continue;
        }
      }
    }

    // 3. Top-level `function name` / `async function name` / `class Name`
    const fnOrClass = /^(?:async\s+function\*?|function\*?|class)\s+([A-Za-z_$][\w$]*)\b/.exec(trimmed);
    if (fnOrClass) {
      const stmtBody = trimmed.endsWith(";") ? trimmed : `${trimmed};`;
      out.push(`${prefix}${stmtBody} globalThis.${fnOrClass[1]} = ${fnOrClass[1]};`);
      continue;
    }

    // 4. Trailing bare expression -> auto-return (matches Python REPL semantics)
    if (isLast && !trimmed.startsWith("{")) {
      const headWord = /^([A-Za-z_$][\w$]*)/.exec(trimmed)?.[1] || "";
      const isAsyncFn = headWord === "async" && /^async\s+function\b/.test(trimmed);
      if (!NON_RETURN_KEYWORDS.has(headWord) && !isAsyncFn) {
        const expr = trimmed.replace(/;\s*$/, "");
        out.push(`${prefix}return (${expr});`);
        continue;
      }
    }

    out.push(stmts[idx]);
  }

  const candidate = `(async () => {\n${out.join("\n")}\n})()`;
  try {
    new vm.Script(candidate, { filename: "<eval>" });
    return candidate;
  } catch {
    return `(async () => {\n${code}\n})()`;
  }
}

async function execCell(code) {
  const usesAwait = /\bawait\b/.test(code);
  if (usesAwait) {
    const wrapped = wrapAsyncCell(code);
    return await vm.runInContext(wrapped, ctx, { filename: "<eval>" });
  }
  return await vm.runInContext(code, ctx, { filename: "<eval>" });
}

sendProto({ ready: true });

const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
rl.on("line", async (line) => {
  const trimmed = line.trim();
  if (!trimmed) return;
  rl.pause();
  cellStdout = "";
  cellStderr = "";
  process.stdout.write = (chunk) => {
    cellStdout += typeof chunk === "string" ? chunk : Buffer.from(chunk).toString("utf8");
    return true;
  };
  process.stderr.write = (chunk) => {
    cellStderr += typeof chunk === "string" ? chunk : Buffer.from(chunk).toString("utf8");
    return true;
  };
  try {
    const req = JSON.parse(trimmed);
    const val = await execCell(req.code || "");
    const valueStr = val === undefined ? null : (typeof val === "string" ? val : util.inspect(val, { depth: 4, maxArrayLength: 100 }));
    process.stdout.write = origStdoutWrite;
    process.stderr.write = origStderrWrite;
    sendProto({
      ok: true,
      stdout: cellStdout,
      stderr: cellStderr,
      value: valueStr,
      error: null,
      rss_mb: rssMb(),
    });
  } catch (err) {
    process.stdout.write = origStdoutWrite;
    process.stderr.write = origStderrWrite;
    sendProto({
      ok: false,
      stdout: cellStdout,
      stderr: cellStderr,
      value: null,
      error: err && err.stack ? String(err.stack) : String(err),
      rss_mb: rssMb(),
    });
  } finally {
    rl.resume();
  }
});
