//! Parses rustc/Cargo `.d` Makefile depfiles to capture every source file,
//! `include_str!`/`include_bytes!` asset, proc-macro read, and generated file.

use std::collections::BTreeSet;
use std::path::Path;

/// Extract all unique dependency input paths from a rustc `.d` file.
/// Handles line continuations (`\`), escaped spaces (`\ `), and Windows drive letters (`C:\`).
pub fn parse_depfile(content: &str) -> Vec<String> {
    let joined = content.replace("\\\r\n", " ").replace("\\\n", " ");
    let mut deps = BTreeSet::new();

    for line in joined.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // Skip Cargo env-dep comments (`# env-dep:...`) or find the `target: deps...` colon.
        // On Windows, target paths can start with `C:\`, so ignore colons immediately followed by `\` or `/`.
        let Some(rhs) = split_target_deps(line) else {
            continue;
        };
        for tok in tokenize_deps(rhs) {
            if !tok.is_empty() {
                deps.insert(tok);
            }
        }
    }

    deps.into_iter().collect()
}

/// Find the separator `:` between target and dependencies (skipping Windows drive letter colons).
fn split_target_deps(line: &str) -> Option<&str> {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            // Skip escaped colon or space in target name (only for `\ ` or `\:`)
            let next = bytes[i + 1];
            if next == b' ' || next == b':' {
                i += 2;
                continue;
            }
        }
        if bytes[i] == b':' {
            let next = bytes.get(i + 1).copied();
            if next == Some(b' ') || next == Some(b'\t') || next.is_none() {
                return Some(&line[i + 1..]);
            }
        }
        i += 1;
    }
    None
}

/// Split RHS dependency list respecting `\ ` escaped spaces while preserving Windows backslashes.
fn tokenize_deps(rhs: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let chars: Vec<char> = rhs.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        let ch = chars[i];
        if ch == '\\' && i + 1 < chars.len() && chars[i + 1] == ' ' {
            cur.push(' ');
            i += 2;
            continue;
        }
        if ch.is_whitespace() {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            i += 1;
            continue;
        }
        cur.push(ch);
        i += 1;
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Filter out non-existent virtual entries and resolve relative paths against cwd (Cargo's rustc working dir)
/// before checking existence, falling back to depfile.parent().
/// Returns `None` when a listed file is gone: an entry stored without it would never notice
/// its next version.
pub fn existing_dep_files(depfile: &Path, content: &str) -> Option<Vec<String>> {
    let cwd = std::env::current_dir().ok();
    let base = depfile.parent();
    let mut out = BTreeSet::new();
    for raw in parse_depfile(content) {
        let p = Path::new(&raw);
        let resolved = if p.is_absolute() {
            Some(p.to_path_buf())
        } else if let Some(c) = cwd.as_deref()
            && c.join(p).is_file()
        {
            Some(c.join(p))
        } else if let Some(b) = base
            && b.join(p).is_file()
        {
            Some(b.join(p))
        } else {
            None
        };
        let abs = resolved.filter(|p| p.is_file())?;
        // Store the lexically normalized absolute path without filesystem canonicalize syscalls
        // so CAS lookups stay valid across different target dirs/cwds and `./` / `../` spellings.
        out.insert(crate::cas::normalize_lexical(&abs.to_string_lossy()));
    }
    Some(out.into_iter().collect())
}

/// Unescape a rustc `# env-dep:` value (handles `\n`, `\r`, `\t`, `\0`, `\\`).
fn unescape_env_dep(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('0') => out.push('\0'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// Extract `# env-dep:` entries from a rustc `.d` file.
/// Distinguishes unset variables (`None`) from set-empty variables (`Some("")`).
pub fn parse_env_deps(content: &str) -> Vec<(String, Option<String>)> {
    let mut map = std::collections::BTreeMap::new();
    for raw in content.lines() {
        let line = raw.trim_start();
        let Some(rest) = line.strip_prefix("# env-dep:") else {
            continue;
        };
        if let Some((name, val)) = rest.split_once('=') {
            let name = name.trim();
            if !name.is_empty() {
                map.insert(name.to_string(), Some(unescape_env_dep(val)));
            }
        } else {
            let name = rest.trim();
            if !name.is_empty() {
                map.insert(name.to_string(), None);
            }
        }
    }
    map.into_iter().collect()
}

/// Encode `(name, Option<value>)` env deps into a lossless line-based format for CAS storage.
pub fn encode_env_deps(deps: &[(String, Option<String>)]) -> String {
    let mut out = String::new();
    for (name, val) in deps {
        let mut esc_name = String::with_capacity(name.len());
        for ch in name.chars() {
            match ch {
                '\\' => esc_name.push_str("\\\\"),
                '\n' => esc_name.push_str("\\n"),
                '\r' => esc_name.push_str("\\r"),
                '\t' => esc_name.push_str("\\t"),
                '\0' => esc_name.push_str("\\0"),
                other => esc_name.push(other),
            }
        }
        match val {
            None => {
                out.push_str(&esc_name);
                out.push_str("\t0\n");
            }
            Some(v) => {
                out.push_str(&esc_name);
                out.push_str("\t1\t");
                for ch in v.chars() {
                    match ch {
                        '\\' => out.push_str("\\\\"),
                        '\n' => out.push_str("\\n"),
                        '\r' => out.push_str("\\r"),
                        '\t' => out.push_str("\\t"),
                        '\0' => out.push_str("\\0"),
                        other => out.push(other),
                    }
                }
                out.push('\n');
            }
        }
    }
    out
}

/// Decode env deps written by `encode_env_deps`.
pub fn decode_env_deps(content: &str) -> Vec<(String, Option<String>)> {
    let mut out = Vec::new();
    for line in content.lines() {
        if line.is_empty() {
            continue;
        }
        let mut parts = line.splitn(3, '\t');
        let (Some(name), Some(flag)) = (parts.next(), parts.next()) else {
            continue;
        };
        let key = unescape_env_dep(name);
        if flag == "0" {
            out.push((key, None));
        } else if flag == "1" {
            out.push((key, Some(unescape_env_dep(parts.next().unwrap_or("")))));
        }
    }
    out
}
