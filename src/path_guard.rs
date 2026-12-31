//! Unified path containment, URI conversion, and UTF-16 position helpers shared
//! across AST, LSP, DAP, and output-minimization modules.

use std::{
    borrow::Cow,
    fs,
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use regex::RegexBuilder;

#[cfg_attr(not(windows), allow(dead_code))]
fn strip_windows_verbatim_str(s: &str) -> Cow<'_, str> {
    if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
        return Cow::Owned(format!(r"\\{unc}"));
    }
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        return Cow::Borrowed(rest);
    }
    Cow::Borrowed(s)
}

/// Strip Windows verbatim path prefixes (`\\?\C:\...` -> `C:\...`, `\\?\UNC\...` -> `\\...`)
/// returned by `std::fs::canonicalize()` so paths match `omp-edit`, `omp-shell`, LSP URIs,
/// and child runtimes consistently on Windows.
pub fn strip_windows_verbatim(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(s) = path.to_str() {
            let stripped = strip_windows_verbatim_str(s);
            if matches!(stripped, Cow::Owned(_)) || stripped.len() != s.len() {
                return PathBuf::from(stripped.as_ref());
            }
        }
    }
    path
}

/// Canonicalize `path` and strip any Windows `\\?\` verbatim prefix.
pub fn canonicalize_clean(path: &Path) -> std::io::Result<PathBuf> {
    path.canonicalize().map(strip_windows_verbatim)
}

/// Resolve and validate an absolute project root directory.
pub fn resolve_root(root: &Path) -> Result<PathBuf> {
    let canonical = canonicalize_clean(root)
        .with_context(|| format!("resolve project root {}", root.display()))?;
    ensure!(
        canonical.is_dir(),
        "project root is not a directory: {}",
        canonical.display()
    );
    ensure!(
        canonical.parent().is_some(),
        "refusing to use filesystem root as project root: {} (pass a specific repository or subdirectory instead)",
        canonical.display()
    );
    Ok(canonical)
}

/// Resolve a file or directory inside `root` (relative to `root` or already inside `root`),
/// forbidding `.git` traversal and escapes outside `root`.
pub fn resolve_in_root(root: &Path, input: &Path) -> Result<PathBuf> {
    let clean_root = strip_windows_verbatim(root.to_path_buf());
    let joined = if input.is_absolute() {
        input.to_path_buf()
    } else {
        clean_root.join(input)
    };
    let canonical = match canonicalize_clean(&joined) {
        Ok(p) => p,
        Err(err) => {
            if err.kind() == std::io::ErrorKind::NotFound
                && let Some(hint) = suggest_existing_siblings(&clean_root, &joined)
            {
                bail!(
                    "resolve path {}: No such file or directory ({hint})",
                    input.display()
                );
            }
            return Err(err).with_context(|| format!("resolve path {}", input.display()));
        }
    };
    ensure!(
        canonical.starts_with(&clean_root),
        "path escapes project root: {}",
        input.display()
    );
    ensure!(
        !contains_git_dir(&canonical, &clean_root),
        "access to .git metadata is not allowed: {}",
        input.display()
    );
    Ok(canonical)
}

/// Resolve an existing regular file inside `root`.
pub fn resolve_file_in_root(root: &Path, input: &Path) -> Result<PathBuf> {
    let path = resolve_in_root(root, input)?;
    ensure!(
        path.is_file(),
        "expected an existing file inside root: {}",
        input.display()
    );
    Ok(path)
}

/// Resolve a destination path inside `root` whose leaf file may not exist yet.
pub fn resolve_new_path_in_root(root: &Path, input: &Path) -> Result<PathBuf> {
    let clean_root = strip_windows_verbatim(root.to_path_buf());
    let candidate = if input.is_absolute() {
        input.to_path_buf()
    } else {
        clean_root.join(input)
    };
    let mut normalized = PathBuf::new();
    for comp in candidate.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                ensure!(
                    normalized.pop(),
                    "destination escapes filesystem root: {}",
                    input.display()
                );
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    let parent = normalized
        .parent()
        .with_context(|| format!("invalid destination path: {}", input.display()))?;
    let file_name = normalized
        .file_name()
        .with_context(|| format!("destination missing file name: {}", input.display()))?;
    let canonical_parent = canonicalize_clean(parent)
        .with_context(|| format!("destination parent does not exist: {}", parent.display()))?;
    ensure!(
        canonical_parent.starts_with(&clean_root),
        "destination escapes project root: {}",
        input.display()
    );
    let final_path = canonical_parent.join(file_name);
    ensure!(
        !contains_git_dir(&final_path, &clean_root),
        "cannot write into .git directory: {}",
        input.display()
    );
    Ok(final_path)
}

/// Resolve a destination path inside `root` whose parent directories and leaf file
/// may not exist yet (for `batch_edit` create mode). Does not touch disk.
pub fn resolve_creatable_path_in_root(root: &Path, input: &Path) -> Result<PathBuf> {
    let clean_root = strip_windows_verbatim(root.to_path_buf());
    let candidate = if input.is_absolute() {
        input.to_path_buf()
    } else {
        clean_root.join(input)
    };
    let mut normalized = PathBuf::new();
    for comp in candidate.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                ensure!(
                    normalized.pop(),
                    "destination escapes filesystem root: {}",
                    input.display()
                );
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    let file_name = normalized
        .file_name()
        .with_context(|| format!("destination missing file name: {}", input.display()))?
        .to_os_string();
    let parent = normalized
        .parent()
        .with_context(|| format!("invalid destination path: {}", input.display()))?;

    let mut cur = parent.to_path_buf();
    let mut missing_tail = Vec::new();
    while !cur.exists() {
        let seg = cur
            .file_name()
            .with_context(|| format!("destination ancestor does not exist: {}", input.display()))?
            .to_os_string();
        missing_tail.push(seg);
        cur = cur
            .parent()
            .with_context(|| format!("destination escapes filesystem root: {}", input.display()))?
            .to_path_buf();
    }
    ensure!(
        cur.is_dir(),
        "destination parent is not a directory: {}",
        cur.display()
    );
    let canonical_ancestor = canonicalize_clean(&cur)
        .with_context(|| format!("resolve destination ancestor {}", cur.display()))?;
    ensure!(
        canonical_ancestor.starts_with(&clean_root),
        "destination escapes project root: {}",
        input.display()
    );

    let mut final_path = canonical_ancestor;
    for seg in missing_tail.into_iter().rev() {
        final_path.push(seg);
    }
    final_path.push(file_name);
    ensure!(
        !contains_git_dir(&final_path, &clean_root),
        "cannot write into .git directory: {}",
        input.display()
    );
    Ok(final_path)
}

/// Format a path relative to `root` with forward slashes for display & patches.
pub fn display_relative(root: &Path, absolute: &Path) -> String {
    let clean_root = strip_windows_verbatim(root.to_path_buf());
    let clean_abs = strip_windows_verbatim(absolute.to_path_buf());
    let rel = clean_abs.strip_prefix(&clean_root).unwrap_or(&clean_abs);
    let mut parts = Vec::new();
    for comp in rel.components() {
        if let Component::Normal(s) = comp {
            parts.push(s.to_string_lossy().into_owned());
        }
    }
    if parts.is_empty() {
        ".".to_owned()
    } else {
        parts.join("/")
    }
}

/// Read a bounded UTF-8 text file safely.
pub fn read_utf8_file(path: &Path, max_bytes: u64) -> Result<String> {
    let meta = fs::metadata(path).with_context(|| format!("stat {}", path.display()))?;
    ensure!(meta.is_file(), "not a regular file: {}", path.display());
    ensure!(
        meta.len() <= max_bytes,
        "file exceeds {max_bytes} byte limit: {}",
        path.display()
    );
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    ensure!(
        !bytes.contains(&0),
        "expected UTF-8 text file (NUL byte found): {}",
        path.display()
    );
    String::from_utf8(bytes).with_context(|| format!("file is not valid UTF-8: {}", path.display()))
}

fn suggest_existing_siblings(clean_root: &Path, joined: &Path) -> Option<String> {
    let mut normalized = PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    return None;
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    if !normalized.starts_with(clean_root) || contains_git_dir(&normalized, clean_root) {
        return None;
    }

    let missing_name = normalized
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_owned();
    let missing_ext = Path::new(&missing_name)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    let missing_stem = Path::new(&missing_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();

    let mut cur = normalized.parent()?;
    let mut target_dir = None;
    let mut is_direct_parent = false;
    for depth in 0..=2 {
        if !cur.starts_with(clean_root) || contains_git_dir(cur, clean_root) {
            return None;
        }
        if cur.is_dir()
            && let Ok(canon_dir) = canonicalize_clean(cur)
            && canon_dir.starts_with(clean_root)
            && !contains_git_dir(&canon_dir, clean_root)
        {
            target_dir = Some(canon_dir);
            is_direct_parent = depth == 0;
            break;
        }
        if cur == clean_root {
            break;
        }
        let Some(parent) = cur.parent() else {
            break;
        };
        cur = parent;
    }
    let dir = target_dir?;

    let mut entries: Vec<(u8, String)> = Vec::new();
    let read_dir = fs::read_dir(&dir).ok()?;
    for entry in read_dir.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if matches!(
            name.as_str(),
            ".git" | "node_modules" | "target" | ".cache" | ".DS_Store"
        ) {
            continue;
        }
        let is_dir = entry.file_type().is_ok_and(|ft| ft.is_dir());
        let display = if is_dir { format!("{name}/") } else { name.clone() };
        let rank = if is_direct_parent {
            let lower_name = name.to_ascii_lowercase();
            let same_ext = missing_ext.as_deref().is_some_and(|ext| {
                Path::new(&lower_name)
                    .extension()
                    .and_then(|e| e.to_str())
                    == Some(ext)
            });
            let shares_stem = !missing_stem.is_empty()
                && missing_stem.len() >= 2
                && lower_name.contains(&missing_stem);
            match (is_dir, same_ext, shares_stem) {
                (false, true, true) => 0,
                (false, true, false) => 1,
                (false, false, true) => 2,
                (false, false, false) => 3,
                (true, _, true) => 4,
                (true, _, false) => 5,
            }
        } else {
            u8::from(!is_dir)
        };
        entries.push((rank, display));
        if entries.len() >= 64 {
            break;
        }
    }
    if entries.is_empty() {
        return None;
    }

    entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let total = entries.len();
    let max_show = 8;
    let mut shown: Vec<String> = entries
        .into_iter()
        .take(max_show)
        .map(|(_, d)| d)
        .collect();
    if total > max_show {
        shown.push(format!("... (+{} more)", total - max_show));
    }
    let rel_dir = display_relative(clean_root, &dir);
    let label = if rel_dir.is_empty() || rel_dir == "." {
        ".".to_owned()
    } else {
        rel_dir
    };
    Some(format!("existing in {label}/: {}", shown.join(", ")))
}

fn contains_git_dir(path: &Path, root: &Path) -> bool {
    let rel = path.strip_prefix(root).unwrap_or(path);
    rel.components().any(|c| match c {
        Component::Normal(name) => name.eq_ignore_ascii_case(".git"),
        _ => false,
    })
}

/// Convert a canonical filesystem path into a standard `file://` URI (RFC 8089).
pub fn path_to_file_uri(path: &Path) -> Result<String> {
    let clean = strip_windows_verbatim(path.to_path_buf());
    let raw = clean
        .to_str()
        .with_context(|| format!("non-UTF-8 path cannot form file URI: {}", clean.display()))?;
    let normalized = raw.replace('\\', "/");
    let mut out = String::with_capacity(normalized.len() + 16);
    if normalized.starts_with('/') {
        out.push_str("file://");
    } else {
        out.push_str("file:///");
    }
    for (idx, seg) in normalized.split('/').enumerate() {
        if idx > 0 {
            out.push('/');
        }
        // Keep Windows drive colon (`C:`) unescaped in the first segment.
        if idx == 0
            && seg.len() == 2
            && seg.as_bytes()[0].is_ascii_alphabetic()
            && seg.as_bytes()[1] == b':'
        {
            out.push_str(seg);
            continue;
        }
        for &b in seg.as_bytes() {
            if is_uri_unreserved(b) {
                out.push(char::from(b));
            } else {
                use std::fmt::Write;
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    Ok(out)
}

/// Convert a `file://` URI back into a local `PathBuf`.
pub fn file_uri_to_path(uri: &str) -> Result<PathBuf> {
    let rest = uri
        .strip_prefix("file://")
        .with_context(|| format!("expected file:// URI, got {uri}"))?;
    let path_part = if let Some(stripped) = rest.strip_prefix("localhost/") {
        format!("/{stripped}")
    } else {
        rest.to_owned()
    };
    let decoded = percent_decode(&path_part)?;
    #[cfg(windows)]
    let decoded = {
        let b = decoded.as_bytes();
        if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' {
            decoded[1..].replace('/', "\\")
        } else {
            decoded.replace('/', "\\")
        }
    };
    Ok(PathBuf::from(decoded))
}

fn is_uri_unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~')
}

fn percent_decode(input: &str) -> Result<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            ensure!(i + 2 < bytes.len(), "truncated percent escape in URI");
            let hi = hex_val(bytes[i + 1])?;
            let lo = hex_val(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).context("URI path is not valid UTF-8")
}

fn hex_val(b: u8) -> Result<u8> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => bail!("invalid hex digit in URI escape"),
    }
}

/// Convert a UTF-8 byte column within a line into an LSP UTF-16 code-unit offset.
pub fn utf8_col_to_utf16(line: &str, byte_col: usize) -> u32 {
    let clamped = byte_col.min(line.len());
    let prefix = &line[..line.floor_char_boundary(clamped)];
    prefix.encode_utf16().count() as u32
}

/// Convert an LSP UTF-16 code-unit offset within a line into a UTF-8 byte index.
pub fn utf16_col_to_utf8(line: &str, utf16_col: u32) -> Result<usize> {
    let clean = line.strip_suffix('\r').unwrap_or(line);
    let mut units = 0u32;
    for (byte_idx, ch) in clean.char_indices() {
        if units == utf16_col {
            return Ok(byte_idx);
        }
        let w = ch.len_utf16() as u32;
        ensure!(
            units + w <= utf16_col,
            "UTF-16 column {utf16_col} splits a surrogate pair"
        );
        units += w;
    }
    ensure!(
        units == utf16_col,
        "UTF-16 column {utf16_col} exceeds line length ({units})"
    );
    Ok(clean.len())
}

/// Resolve a 0-based LSP `(line, utf16_character)` from either explicit 1-based `line`/`column`
/// or a `symbol` specifier (`name` or `name#occurrence`, optionally constrained to 1-based `line`).
pub fn resolve_lsp_position(
    text: &str,
    line: Option<u32>,
    column: Option<u32>,
    symbol: Option<&str>,
) -> Result<(u32, u32)> {
    let lines: Vec<&str> = text.split('\n').collect();
    if let Some(line_num) = line {
        ensure!(
            line_num >= 1 && (line_num as usize) <= lines.len(),
            "line {line_num} is outside document (1..={})",
            lines.len()
        );
    }

    if let Some(sym_spec) = symbol.map(str::trim).filter(|s| !s.is_empty()) {
        let (sym, occurrence) = parse_symbol_spec(sym_spec);
        let escaped = regex::escape(sym);
        let is_ident = !sym.is_empty()
            && sym
                .chars()
                .all(|c| c.is_alphanumeric() || c == '_' || c == '$');
        let pattern = if is_ident {
            format!(r"\b{escaped}\b")
        } else {
            escaped
        };

        let start = line.map_or(0, |l| (l - 1) as usize);
        let end = line.map_or(lines.len(), |l| l as usize);

        for case_insensitive in [false, true] {
            let re = RegexBuilder::new(&pattern)
                .case_insensitive(case_insensitive)
                .build()
                .context("compile symbol lookup regex")?;
            let mut seen = 0usize;
            for (idx, row) in lines.iter().enumerate().take(end).skip(start) {
                for m in re.find_iter(row) {
                    seen += 1;
                    if seen == occurrence {
                        return Ok((idx as u32, utf8_col_to_utf16(row, m.start())));
                    }
                }
            }
            if seen > 0 {
                break;
            }
        }
        if let Some(line_num) = line {
            let nearest = find_nearest_symbol_lines(&lines, line_num, &pattern);
            if nearest.is_empty() {
                let hint = describe_partial_name(&lines, sym, line_num)
                    .unwrap_or_else(|| "occurs nowhere in the file".to_owned());
                bail!("symbol '{sym_spec}' not found on line {line_num}; {hint}");
            }
            let joined = nearest
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            let label = if nearest.len() == 1 { "line" } else { "lines" };
            bail!("symbol '{sym_spec}' not found on line {line_num}; nearest: {label} {joined}");
        }
        if let Some(hint) = describe_partial_name(&lines, sym, 1) {
            bail!("symbol '{sym_spec}' not found in document; {hint}");
        }
        bail!("symbol '{sym_spec}' not found in document");
    }

    let line_num = line.context("provide either `symbol` or `line`")?;
    let row = lines[(line_num - 1) as usize];
    if let Some(col_num) = column {
        ensure!(col_num >= 1, "column is 1-based");
        let byte_idx = row
            .char_indices()
            .nth((col_num - 1) as usize)
            .map_or(row.len(), |(idx, _)| idx);
        return Ok((line_num - 1, utf8_col_to_utf16(row, byte_idx)));
    }
    let first_non_ws = row.find(|c: char| !c.is_whitespace()).unwrap_or(0);
    Ok((line_num - 1, utf8_col_to_utf16(row, first_non_ws)))
}

const MAX_SUGGESTED_NAME_LENGTH: usize = 100;

/// For a symbol name that only appears inside longer identifiers, return a hint naming
/// the nearest longer identifier (ignoring >100-char hashes/minified blobs).
fn describe_partial_name(lines: &[&str], symbol: &str, target_line_1based: u32) -> Option<String> {
    let part = symbol.to_lowercase();
    if part.is_empty() {
        return None;
    }
    let mut nearest: Option<(String, u32, u32)> = None;
    for (idx, text) in lines.iter().enumerate() {
        let line_no = (idx + 1) as u32;
        let dist = line_no.abs_diff(target_line_1based);
        if let Some((_, _, best_dist)) = nearest
            && dist >= best_dist
        {
            continue;
        }
        if !text.to_lowercase().contains(&part) {
            continue;
        }
        let word = text
            .split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
            .find(|w| {
                !w.is_empty()
                    && w.chars().count() <= MAX_SUGGESTED_NAME_LENGTH
                    && w.to_lowercase().contains(&part)
            });
        if let Some(name) = word {
            nearest = Some((name.to_owned(), line_no, dist));
        }
    }
    nearest.map(|(name, line, _)| format!("only part of \"{name}\" on line {line}"))
}

fn find_nearest_symbol_lines(lines: &[&str], target_line_1based: u32, pattern: &str) -> Vec<u32> {
    let total = lines.len() as i64;
    let target = target_line_1based as i64;
    for case_insensitive in [false, true] {
        let Ok(re) = RegexBuilder::new(pattern)
            .case_insensitive(case_insensitive)
            .build()
        else {
            return Vec::new();
        };
        let mut nearest = Vec::with_capacity(3);
        let mut before = (target - 1).min(total);
        let mut after = (target + 1).max(1);
        while nearest.len() < 3 && (before >= 1 || after <= total) {
            let take_before = after > total || (before >= 1 && (target - before) <= (after - target));
            let candidate = if take_before {
                let c = before;
                before -= 1;
                c
            } else {
                let c = after;
                after += 1;
                c
            };
            if let Some(row) = lines.get((candidate - 1) as usize)
                && re.is_match(row)
            {
                nearest.push(candidate as u32);
            }
        }
        if !nearest.is_empty() {
            return nearest;
        }
    }
    Vec::new()
}

fn parse_symbol_spec(spec: &str) -> (&str, usize) {
    if let Some((name, num)) = spec.rsplit_once('#')
        && !name.is_empty()
        && let Ok(n) = num.parse::<usize>()
        && n >= 1
    {
        return (name, n);
    }
    (spec, 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uri_roundtrip_and_utf16_conversion() -> Result<()> {
        #[cfg(windows)]
        let (p, expected_prefix) = (
            Path::new(r"C:\tmp\hello world\测试.rs"),
            "file:///C:/tmp/hello%20world/",
        );
        #[cfg(not(windows))]
        let (p, expected_prefix) = (
            Path::new("/tmp/hello world/测试.rs"),
            "file:///tmp/hello%20world/",
        );
        let uri = path_to_file_uri(p)?;
        assert!(uri.starts_with(expected_prefix), "unexpected uri: {uri}");
        assert_eq!(file_uri_to_path(&uri)?, p);

        let line = "let s = \"🙂\"; foo();";
        let foo_byte = line.find("foo").unwrap();
        let u16_col = utf8_col_to_utf16(line, foo_byte);
        // "🙂" is 4 UTF-8 bytes and 2 UTF-16 code units.
        assert_eq!(utf16_col_to_utf8(line, u16_col)?, foo_byte);
        Ok(())
    }

    #[test]
    fn symbol_position_supports_occurrences_and_line_filter() -> Result<()> {
        let text = "fn alpha() {}\nlet x = alpha() + alpha();\n";
        assert_eq!(resolve_lsp_position(text, None, None, Some("alpha"))?, (0, 3));
        assert_eq!(
            resolve_lsp_position(text, Some(2), None, Some("alpha#2"))?,
            (1, 18)
        );
        Ok(())
    }

    #[test]
    fn resolve_root_rejects_filesystem_root() {
        #[cfg(windows)]
        let fs_root = Path::new(r"C:\");
        #[cfg(not(windows))]
        let fs_root = Path::new("/");
        let err = resolve_root(fs_root).unwrap_err();
        assert!(
            err.to_string().contains("refusing to use filesystem root"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn resolve_creatable_path_allows_nested_new_dirs_and_blocks_escapes() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = resolve_root(tmp.path())?;
        let nested = resolve_creatable_path_in_root(&root, Path::new("a/b/c/new_file.txt"))?;
        assert_eq!(nested, root.join("a/b/c/new_file.txt"));
        assert!(!root.join("a").exists(), "must not create directories on disk");

        assert!(resolve_creatable_path_in_root(&root, Path::new("../outside.txt")).is_err());
        assert!(resolve_creatable_path_in_root(&root, Path::new(".git/config")).is_err());
        assert!(resolve_creatable_path_in_root(&root, Path::new("sub/.git/hooks/pre-commit")).is_err());
        Ok(())
    }

    #[test]
    fn strips_windows_verbatim_prefixes() {
        assert_eq!(
            strip_windows_verbatim_str(r"\\?\C:\Users\demo\repo"),
            r"C:\Users\demo\repo"
        );
        assert_eq!(strip_windows_verbatim_str(r"\\?\C:\"), r"C:\");
        assert_eq!(
            strip_windows_verbatim_str(r"\\?\UNC\server\share\file.rs"),
            r"\\server\share\file.rs"
        );
        assert_eq!(strip_windows_verbatim_str("/tmp/demo"), "/tmp/demo");
        assert_eq!(
            strip_windows_verbatim_str(r"C:\Users\demo"),
            r"C:\Users\demo"
        );
    }

    #[test]
    fn resolve_in_root_suggests_siblings_on_not_found_and_respects_root_boundary() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = resolve_root(tmp.path())?;
        fs::create_dir_all(root.join("backend/core/lineage"))?;
        fs::create_dir_all(root.join("backend/app/data_collect"))?;
        fs::create_dir_all(root.join(".git"))?;
        fs::write(root.join("backend/core/lineage/model.go"), "package lineage\n")?;
        fs::write(root.join("backend/core/lineage/recorder.go"), "package lineage\n")?;
        fs::write(root.join("backend/app/register.go"), "package app\n")?;
        fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n")?;

        let err1 = resolve_in_root(&root, Path::new("backend/core/lineage/lineage.go"))
            .unwrap_err()
            .to_string();
        assert!(err1.contains("existing in backend/core/lineage/:"), "{err1}");
        assert!(err1.contains("model.go"), "{err1}");
        assert!(err1.contains("recorder.go"), "{err1}");

        let err2 = resolve_in_root(&root, Path::new("backend/app/init.go"))
            .unwrap_err()
            .to_string();
        assert!(err2.contains("existing in backend/app/:"), "{err2}");
        assert!(err2.contains("register.go"), "{err2}");

        let err_missing_dir = resolve_in_root(&root, Path::new("backend/app/no_such_dir/file.go"))
            .unwrap_err()
            .to_string();
        assert!(err_missing_dir.contains("existing in backend/app/:"), "{err_missing_dir}");

        let err_escape = resolve_in_root(&root, Path::new("../definitely_outside.txt"))
            .unwrap_err()
            .to_string();
        assert!(!err_escape.contains("existing in"), "{err_escape}");

        let err_git = resolve_in_root(&root, Path::new(".git/missing"))
            .unwrap_err()
            .to_string();
        assert!(!err_git.contains("existing in"), "{err_git}");

        Ok(())
    }

    #[test]
    fn resolve_lsp_position_suggests_nearest_lines_when_symbol_misses_target_line() {
        let err1 = resolve_lsp_position("run();\nstop();\n", Some(2), None, Some("run"))
            .unwrap_err()
            .to_string();
        assert!(err1.contains("nearest: line 1"), "{err1}");

        let multi = "run();\n\nrun();\n\nrun();\n\nrun();\nrun();\n";
        let err2 = resolve_lsp_position(multi, Some(6), None, Some("run"))
            .unwrap_err()
            .to_string();
        assert!(err2.contains("nearest: lines 5, 7, 8"), "{err2}");

        let err3 = resolve_lsp_position("RUNNER();\n\nRUN();\n", Some(2), None, Some("run"))
            .unwrap_err()
            .to_string();
        assert!(err3.contains("nearest: line 3"), "{err3}");

        let err4 = resolve_lsp_position("alpha();\nbeta();\n", Some(1), None, Some("missing"))
            .unwrap_err()
            .to_string();
        assert!(err4.contains("occurs nowhere in the file"), "{err4}");
    }

    #[test]
    fn resolve_lsp_position_describes_partial_name_and_skips_long_blobs() {
        let err_line = resolve_lsp_position(
            "fn compute_score_v1() {}\nlet x = 1;\nfn compute_score_v2() {}\n",
            Some(3),
            None,
            Some("compute_score"),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err_line.contains("only part of \"compute_score_v2\" on line 3"),
            "{err_line}"
        );

        let err_doc = resolve_lsp_position(
            "let a = 1;\nfn handle_request_timeout() {}\n",
            None,
            None,
            Some("request_timeout"),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err_doc.contains("only part of \"handle_request_timeout\" on line 2"),
            "{err_doc}"
        );

        let long_blob = format!("let s = \"{}needle{}\";\n", "a".repeat(60), "b".repeat(60));
        let err_blob = resolve_lsp_position(&long_blob, Some(1), None, Some("needle"))
            .unwrap_err()
            .to_string();
        assert!(
            err_blob.contains("occurs nowhere in the file"),
            "should ignore >100-char token: {err_blob}"
        );
    }
}
