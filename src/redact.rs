//! Deterministic secret & credential redaction for `smart_read`.
//!
//! Guarantees strict **line-number invariance** (every input line maps 1-to-1 to
//! an output line, including inside multi-line PEM private key blocks) so line
//! selectors and diagnostics never shift.

use std::{path::Path, sync::LazyLock};

use regex::Regex;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedactResult {
    pub text: String,
    pub count: usize,
}

static PEM_BEGIN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----").unwrap());
static PEM_END_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"-----END [A-Z0-9 ]*PRIVATE KEY-----").unwrap());

static VENDOR_TOKEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\b(?:gh[pousr]_[A-Za-z0-9]{36}|github_pat_[A-Za-z0-9_]{22,}|sk-(?:proj|ant|live|test)-[A-Za-z0-9_-]{20,}|AKIA[0-9A-Z]{16}|AIza[0-9A-Za-z_-]{35}|xox[baprs]-[0-9A-Za-z-]{10,})\b",
    )
    .unwrap()
});

static SENSITIVE_KV_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(\s*(?:export\s+)?[A-Za-z_][A-Za-z0-9_.-]*\s*[=:]\s*)(.+?)\s*$").unwrap()
});

/// Returns `true` when `OMP_DISABLE_REDACT` explicitly opts out of redaction.
pub fn is_redaction_disabled_by_env() -> bool {
    std::env::var("OMP_DISABLE_REDACT").is_ok_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// Returns `true` for credential/environment config filenames whose values should be
/// redacted by default, excluding `.env.example`/`.sample`/`.template` and ordinary source files.
pub fn is_sensitive_filename(rel_path: &str) -> bool {
    let path = Path::new(rel_path);
    let Some(name_raw) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let name = name_raw.to_ascii_lowercase();

    if name == ".env" || name.starts_with(".env.") {
        for safe_suffix in [".example", ".sample", ".template", ".dist", ".schema"] {
            if name.ends_with(safe_suffix) {
                return false;
            }
        }
        return true;
    }

    if matches!(
        name.as_str(),
        ".npmrc" | ".pypirc" | ".netrc" | "id_rsa" | "id_ed25519" | "id_ecdsa" | "id_dsa"
    ) {
        return true;
    }

    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if matches!(
        ext.as_str(),
        "rs" | "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "py" | "go" | "java" | "c" | "cc"
            | "cpp" | "h" | "hpp" | "md" | "txt" | "vue" | "svelte"
    ) {
        return false;
    }

    name.contains("credentials") || name.contains("secrets") || name.starts_with("secret.")
}

fn is_placeholder_value(unquoted: &str) -> bool {
    let v = unquoted.trim();
    if v.is_empty() {
        return true;
    }
    if v.starts_with('$') || (v.starts_with('<') && v.ends_with('>')) {
        return true;
    }
    if v.len() < 8 && v.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    let lower = v.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "true"
            | "false"
            | "null"
            | "none"
            | "yes"
            | "no"
            | "localhost"
            | "127.0.0.1"
            | "0.0.0.0"
            | "changeme"
            | "change_me"
            | "example"
            | "placeholder"
            | "dummy"
            | "test"
            | "testing"
            | "dev"
            | "development"
            | "production"
            | "staging"
            | "debug"
            | "info"
            | "warn"
            | "error"
    ) {
        return true;
    }
    lower.starts_with("your_")
        || lower.starts_with("your-")
        || lower.starts_with("replace_")
        || lower.starts_with("insert_")
        || lower.starts_with("xxx")
        || lower.starts_with("***")
        || lower.starts_with("[redacted")
}

fn strip_quotes(val: &str) -> &str {
    let t = val.trim();
    if t.len() >= 2
        && ((t.starts_with('"') && t.ends_with('"')) || (t.starts_with('\'') && t.ends_with('\'')))
    {
        &t[1..t.len() - 1]
    } else {
        t
    }
}

/// Redact secrets in `text` while preserving exact `\n` line count and line numbering.
pub fn redact_secrets(text: &str, rel_path: &str) -> RedactResult {
    let sensitive_file = is_sensitive_filename(rel_path);
    let mut out = String::with_capacity(text.len());
    let mut count = 0usize;
    let mut in_pem_key = false;

    for (idx, raw_line) in text.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let has_cr = raw_line.ends_with('\r');
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);

        let replaced = if in_pem_key {
            if PEM_END_RE.is_match(line) {
                in_pem_key = false;
            }
            "[REDACTED]".to_owned()
        } else if PEM_BEGIN_RE.is_match(line) {
            count += 1;
            if PEM_END_RE.is_match(line) {
                "[REDACTED:PRIVATE_KEY]".to_owned()
            } else {
                in_pem_key = true;
                "[REDACTED:PRIVATE_KEY]".to_owned()
            }
        } else {
            let mut line_hits = 0usize;
            let after_tokens = VENDOR_TOKEN_RE.replace_all(line, |caps: &regex::Captures<'_>| {
                line_hits += 1;
                let matched = caps.get(0).map_or("", |m| m.as_str());
                format!("[REDACTED:{}chars]", matched.chars().count())
            });
            count += line_hits;
            let mut current = after_tokens.into_owned();

            if sensitive_file && line_hits == 0 {
                let trimmed = current.trim_start();
                if !trimmed.is_empty()
                    && !trimmed.starts_with('#')
                    && !trimmed.starts_with("//")
                    && let Some(caps) = SENSITIVE_KV_RE.captures(&current)
                {
                    let prefix = caps.get(1).map_or("", |m| m.as_str());
                    let raw_val = caps.get(2).map_or("", |m| m.as_str()).trim();
                    let unquoted = strip_quotes(raw_val);
                    if !is_placeholder_value(unquoted) {
                        count += 1;
                        current = format!("{prefix}[REDACTED:{}chars]", unquoted.chars().count());
                    }
                }
            }
            current
        };

        out.push_str(&replaced);
        if has_cr {
            out.push('\r');
        }
    }

    RedactResult { text: out, count }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_pem_private_key_preserving_exact_line_count() {
        let pem = "header=1\n-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA1234567890\nabcdefghijklmnopqrstuvwxyz\n-----END RSA PRIVATE KEY-----\nfooter=2\n";
        let res = redact_secrets(pem, "certs/server.pem");
        assert_eq!(res.count, 1);
        assert_eq!(res.text.lines().count(), pem.lines().count());
        assert_eq!(
            res.text.split('\n').count(),
            pem.split('\n').count(),
            "exact newline count must be preserved"
        );
        assert!(res.text.contains("header=1\n[REDACTED:PRIVATE_KEY]\n[REDACTED]\n[REDACTED]\n[REDACTED]\nfooter=2\n"));
        assert!(!res.text.contains("MIIEowIBAAKCAQEA"));
    }

    #[test]
    fn redacts_vendor_tokens_in_arbitrary_files() {
        let gh = format!("ghp_{}", "A1b2C3d4E5f6".repeat(3));
        let aws = "AKIAIOSFODNN7EXAMPLE";
        let openai = format!("sk-proj-{}", "xYz9876543210".repeat(2));
        let src = format!("const GH = \"{gh}\";\nconst AWS = \"{aws}\";\nconst AI = \"{openai}\";\n");
        let res = redact_secrets(&src, "src/config.rs");
        assert_eq!(res.count, 3);
        assert!(!res.text.contains(&gh));
        assert!(!res.text.contains(aws));
        assert!(!res.text.contains(&openai));
        assert!(res.text.contains("[REDACTED:40chars]"));
        assert!(res.text.contains("[REDACTED:20chars]"));
    }

    #[test]
    fn sensitive_env_files_redact_real_values_but_spare_examples_placeholders_and_source() {
        let env_body = "# comment\nPORT=8080\nDEBUG=true\nAPI_KEY=super_secret_token_999\nPLACEHOLDER=your_api_key_here\nREF=${OTHER_SECRET}\n";
        let res_env = redact_secrets(env_body, ".env");
        assert_eq!(res_env.count, 1, "only API_KEY should be redacted: {}", res_env.text);
        assert!(res_env.text.contains("PORT=8080"));
        assert!(res_env.text.contains("DEBUG=true"));
        assert!(res_env.text.contains("API_KEY=[REDACTED:22chars]"));
        assert!(res_env.text.contains("PLACEHOLDER=your_api_key_here"));
        assert!(res_env.text.contains("REF=${OTHER_SECRET}"));

        // .env.example is NOT treated as sensitive
        let res_example = redact_secrets(env_body, ".env.example");
        assert_eq!(res_example.count, 0);
        assert_eq!(res_example.text, env_body);

        // Normal Rust source file is NOT treated as sensitive KV
        let rust_code = "let api_key = \"not_a_vendor_prefix_value\";\n";
        let res_rs = redact_secrets(rust_code, "src/secrets_helper.rs");
        assert_eq!(res_rs.count, 0);
        assert_eq!(res_rs.text, rust_code);
    }
}
