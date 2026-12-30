//! Zero-dependency Rust lexer, fail-closed concrete function body stripper,
//! and interface-only SVH calculator for `.rmeta` early cutoff and sibling stubbing.

use std::fs;
use std::path::{Path, PathBuf};

const MAX_CRATE_RS_FILES: usize = 512;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StripHazard {
    LexError(&'static str),
    UnbalancedDelimiters,
    IncludeMacro,
    ParentPathAttr,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum TokKind {
    Ident,
    Punct(char),
    Literal,
}

#[derive(Clone, Debug)]
struct Tok {
    kind: TokKind,
    start: usize,
    end: usize,
}

impl Tok {
    fn text<'a>(&self, src: &'a str) -> &'a str {
        &src[self.start..self.end]
    }
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_cont(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Tokenize Rust source, skipping whitespace and comments (supporting nested `/* ... */`).
/// Handles normal, byte, C, and raw string literals as well as lifetimes vs char literals.
fn lex(src: &str) -> Result<Vec<Tok>, StripHazard> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut out = Vec::new();

    while i < len {
        let b = bytes[i];
        // Whitespace
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Line comment
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Nested block comment
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            let mut depth = 1usize;
            while i < len && depth > 0 {
                if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if depth != 0 {
                return Err(StripHazard::LexError("unclosed block comment"));
            }
            continue;
        }
        // Raw string: r#"..."#, br#"..."#, cr#"..."#
        if let Some(end) = try_lex_raw_string(bytes, i)? {
            out.push(Tok {
                kind: TokKind::Literal,
                start: i,
                end,
            });
            i = end;
            continue;
        }
        // Normal / byte / C string: "...", b"...", c"..."
        if b == b'"' || ((b == b'b' || b == b'c') && i + 1 < len && bytes[i + 1] == b'"') {
            let start = i;
            i = if b == b'"' { i + 1 } else { i + 2 };
            while i < len {
                match bytes[i] {
                    b'\\' => i += 2,
                    b'"' => {
                        i += 1;
                        break;
                    }
                    _ => i += 1,
                }
                if i > len {
                    return Err(StripHazard::LexError("unclosed string literal"));
                }
            }
            if i == len && bytes.last() != Some(&b'"') {
                return Err(StripHazard::LexError("unclosed string literal"));
            }
            out.push(Tok {
                kind: TokKind::Literal,
                start,
                end: i,
            });
            continue;
        }
        // Char literal vs lifetime (and byte char literal b'x')
        if b == b'\'' || (b == b'b' && i + 1 < len && bytes[i + 1] == b'\'') {
            let start = i;
            let quote = if b == b'b' { i + 1 } else { i };
            if quote + 2 < len && bytes[quote + 1] == b'\\' {
                let mut j = quote + 2;
                while j < len && bytes[j] != b'\'' && bytes[j] != b'\n' {
                    if bytes[j] == b'\\' {
                        j += 2;
                    } else {
                        j += 1;
                    }
                }
                if j < len && bytes[j] == b'\'' {
                    i = j + 1;
                    out.push(Tok {
                        kind: TokKind::Literal,
                        start,
                        end: i,
                    });
                    continue;
                }
            } else if quote + 2 < len && bytes[quote + 2] == b'\'' {
                i = quote + 3;
                out.push(Tok {
                    kind: TokKind::Literal,
                    start,
                    end: i,
                });
                continue;
            }
            // Otherwise treat as lifetime punctuation + ident
            if b == b'\'' {
                out.push(Tok {
                    kind: TokKind::Punct('\''),
                    start: i,
                    end: i + 1,
                });
                i += 1;
                continue;
            }
        }
        // Raw identifier r#foo
        if b == b'r' && i + 2 < len && bytes[i + 1] == b'#' && is_ident_start(bytes[i + 2]) {
            let start = i;
            i += 3;
            while i < len && is_ident_cont(bytes[i]) {
                i += 1;
            }
            out.push(Tok {
                kind: TokKind::Ident,
                start,
                end: i,
            });
            continue;
        }
        // Identifier / keyword
        if is_ident_start(b) {
            let start = i;
            i += 1;
            while i < len && is_ident_cont(bytes[i]) {
                i += 1;
            }
            out.push(Tok {
                kind: TokKind::Ident,
                start,
                end: i,
            });
            continue;
        }
        // Number literal (keep simple ASCII spans)
        if b.is_ascii_digit() {
            let start = i;
            i += 1;
            while i < len && (is_ident_cont(bytes[i]) || bytes[i] == b'.') {
                i += 1;
            }
            out.push(Tok {
                kind: TokKind::Literal,
                start,
                end: i,
            });
            continue;
        }
        // Non-ASCII UTF-8 char (inside identifiers or otherwise)
        if b >= 0x80 {
            let ch = src[i..].chars().next().unwrap();
            let start = i;
            i += ch.len_utf8();
            out.push(Tok {
                kind: TokKind::Ident,
                start,
                end: i,
            });
            continue;
        }
        // Single-byte punctuation
        out.push(Tok {
            kind: TokKind::Punct(b as char),
            start: i,
            end: i + 1,
        });
        i += 1;
    }

    Ok(out)
}

fn try_lex_raw_string(bytes: &[u8], start: usize) -> Result<Option<usize>, StripHazard> {
    let len = bytes.len();
    let mut i = start;
    if i >= len {
        return Ok(None);
    }
    match bytes[i] {
        b'r' => i += 1,
        b'b' | b'c' if i + 1 < len && bytes[i + 1] == b'r' => i += 2,
        _ => return Ok(None),
    }
    let mut hashes = 0usize;
    while i < len && bytes[i] == b'#' {
        hashes += 1;
        i += 1;
    }
    if i >= len || bytes[i] != b'"' {
        return Ok(None);
    }
    i += 1;
    while i < len {
        if bytes[i] == b'"' {
            let mut ok = true;
            if i + hashes >= len {
                return Err(StripHazard::LexError("unclosed raw string"));
            }
            for h in 1..=hashes {
                if bytes[i + h] != b'#' {
                    ok = false;
                    break;
                }
            }
            if ok {
                return Ok(Some(i + 1 + hashes));
            }
        }
        i += 1;
    }
    Err(StripHazard::LexError("unclosed raw string"))
}

/// Find the token index of the matching closing delimiter for `tokens[open_idx]`.
fn match_delim(
    tokens: &[Tok],
    open_idx: usize,
    open: char,
    close: char,
) -> Result<usize, StripHazard> {
    let mut depth = 0usize;
    for (idx, t) in tokens.iter().enumerate().skip(open_idx) {
        if t.kind == TokKind::Punct(open) {
            depth += 1;
        } else if t.kind == TokKind::Punct(close) {
            depth -= 1;
            if depth == 0 {
                return Ok(idx);
            }
        }
    }
    Err(StripHazard::UnbalancedDelimiters)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BraceCtx {
    Mod,
    Impl { is_generic: bool },
    Trait,
    Other,
}

fn attr_is_strip_blocker(attr_text: &str) -> bool {
    let t = attr_text.trim();
    t.contains("inline")
        || t.contains("export_name")
        || t.contains("no_mangle")
        || t.contains("macro_export")
        || t.contains("cfg_attr")
        || t.contains("proc_macro")
}

fn attr_is_cfg_test(attr_text: &str) -> bool {
    let compact: String = attr_text.chars().filter(|c| !c.is_whitespace()).collect();
    compact == "#[cfg(test)]"
}

fn body_has_strip_hazard(tokens: &[Tok], src: &str, open_idx: usize, close_idx: usize) -> bool {
    let mut j = open_idx + 1;
    while j < close_idx {
        let t = &tokens[j];
        if t.kind == TokKind::Ident {
            match t.text(src) {
                "macro_rules" => {
                    if tokens
                        .get(j + 1)
                        .is_some_and(|n| n.kind == TokKind::Punct('!'))
                    {
                        return true;
                    }
                }
                "pub" | "impl" | "static" | "no_mangle" | "export_name" => return true,
                "include" | "include_str" | "include_bytes" => {
                    if tokens
                        .get(j + 1)
                        .is_some_and(|n| n.kind == TokKind::Punct('!'))
                    {
                        return true;
                    }
                }
                _ => {}
            }
        }
        j += 1;
    }
    false
}

/// Strip eligible concrete function bodies to `{ loop {} }` (and remove `#[cfg(test)]` items).
/// Fails closed with `Err(StripHazard)` on lex errors, unbalanced delimiters, `include*!`,
/// or parent-relative `#[path = "../..."]`.
pub fn strip_concrete_bodies(src: &str, preserve_lines: bool) -> Result<String, StripHazard> {
    let tokens = lex(src)?;

    // Global fail-closed hazard scan: `include!`, `include_str!`, `include_bytes!`, `#[path = "../..."]`.
    for (idx, t) in tokens.iter().enumerate() {
        if t.kind == TokKind::Ident
            && matches!(t.text(src), "include" | "include_str" | "include_bytes")
            && tokens
                .get(idx + 1)
                .is_some_and(|n| n.kind == TokKind::Punct('!'))
        {
            return Err(StripHazard::IncludeMacro);
        }
        if t.kind == TokKind::Punct('#')
            && tokens
                .get(idx + 1)
                .is_some_and(|n| n.kind == TokKind::Punct('['))
        {
            let close = match_delim(&tokens, idx + 1, '[', ']')?;
            let attr_str = &src[t.start..tokens[close].end];
            if attr_str.contains("path") && (attr_str.contains("../") || attr_str.contains("..\\"))
            {
                return Err(StripHazard::ParentPathAttr);
            }
        }
    }

    let mut replacements: Vec<(usize, usize, String)> = Vec::new();
    let mut ctx_stack: Vec<BraceCtx> = Vec::new();

    // Collect pending attributes & modifiers before the current item.
    let mut pending_attrs: Vec<(usize, usize)> = Vec::new();
    let mut pending_const = false;
    let mut pending_async = false;
    let mut pending_vis = false;
    let mut pending_unsafe = false;
    let mut pending_extern = false;

    let mut i = 0;
    while i < tokens.len() {
        let t = &tokens[i];
        let in_strip_scope = ctx_stack
            .last()
            .is_none_or(|c| matches!(c, BraceCtx::Mod | BraceCtx::Impl { is_generic: false }));

        // Closing brace pops context stack.
        if t.kind == TokKind::Punct('}') {
            let _ = ctx_stack.pop();
            pending_attrs.clear();
            pending_const = false;
            pending_async = false;
            pending_vis = false;
            pending_unsafe = false;
            pending_extern = false;
            i += 1;
            continue;
        }

        if !in_strip_scope {
            if t.kind == TokKind::Punct('{') {
                ctx_stack.push(BraceCtx::Other);
            }
            i += 1;
            continue;
        }

        // Outer attribute #[...] or inner attribute #![...]
        if t.kind == TokKind::Punct('#') {
            if tokens
                .get(i + 1)
                .is_some_and(|n| n.kind == TokKind::Punct('['))
            {
                let close = match_delim(&tokens, i + 1, '[', ']')?;
                pending_attrs.push((t.start, tokens[close].end));
                i = close + 1;
                continue;
            }
            if tokens
                .get(i + 1)
                .is_some_and(|n| n.kind == TokKind::Punct('!'))
                && tokens
                    .get(i + 2)
                    .is_some_and(|n| n.kind == TokKind::Punct('['))
            {
                let close = match_delim(&tokens, i + 2, '[', ']')?;
                i = close + 1;
                continue;
            }
        }

        // Modifiers
        if t.kind == TokKind::Ident {
            match t.text(src) {
                "pub" => {
                    pending_vis = true;
                    i += 1;
                    // Skip pub(...) restriction
                    if tokens.get(i).is_some_and(|n| n.kind == TokKind::Punct('(')) {
                        let close = match_delim(&tokens, i, '(', ')')?;
                        i = close + 1;
                    }
                    continue;
                }
                "const" => {
                    pending_const = true;
                    i += 1;
                    continue;
                }
                "async" => {
                    pending_async = true;
                    i += 1;
                    continue;
                }
                "unsafe" => {
                    pending_unsafe = true;
                    i += 1;
                    continue;
                }
                "extern" => {
                    pending_extern = true;
                    i += 1;
                    if tokens.get(i).is_some_and(|n| n.kind == TokKind::Literal) {
                        i += 1;
                    }
                    continue;
                }
                "mod" => {
                    let is_cfg_test = pending_attrs
                        .iter()
                        .any(|&(s, e)| attr_is_cfg_test(&src[s..e]));
                    let mod_start = pending_attrs.first().map(|&(s, _)| s).unwrap_or(t.start);
                    // Find `{` or `;`
                    let mut j = i + 1;
                    while j < tokens.len()
                        && tokens[j].kind != TokKind::Punct('{')
                        && tokens[j].kind != TokKind::Punct(';')
                    {
                        j += 1;
                    }
                    if j < tokens.len() && tokens[j].kind == TokKind::Punct('{') {
                        let close = match_delim(&tokens, j, '{', '}')?;
                        if is_cfg_test {
                            let rep = if preserve_lines {
                                "\n".repeat(
                                    src[mod_start..tokens[close].end]
                                        .bytes()
                                        .filter(|&b| b == b'\n')
                                        .count(),
                                )
                            } else {
                                String::new()
                            };
                            replacements.push((mod_start, tokens[close].end, rep));
                            i = close + 1;
                        } else {
                            ctx_stack.push(BraceCtx::Mod);
                            i = j + 1;
                        }
                    } else if j < tokens.len() && tokens[j].kind == TokKind::Punct(';') {
                        if is_cfg_test {
                            let rep = if preserve_lines {
                                "\n".repeat(
                                    src[mod_start..tokens[j].end]
                                        .bytes()
                                        .filter(|&b| b == b'\n')
                                        .count(),
                                )
                            } else {
                                String::new()
                            };
                            replacements.push((mod_start, tokens[j].end, rep));
                        }
                        i = j + 1;
                    } else {
                        i = j;
                    }
                    pending_attrs.clear();
                    pending_const = false;
                    pending_async = false;
                    pending_vis = false;
                    pending_unsafe = false;
                    pending_extern = false;
                    continue;
                }
                "trait" => {
                    let mut j = i + 1;
                    while j < tokens.len() && tokens[j].kind != TokKind::Punct('{') {
                        j += 1;
                    }
                    if j < tokens.len() {
                        ctx_stack.push(BraceCtx::Trait);
                        i = j + 1;
                    } else {
                        i = j;
                    }
                    pending_attrs.clear();
                    pending_const = false;
                    pending_async = false;
                    pending_vis = false;
                    pending_unsafe = false;
                    pending_extern = false;
                    continue;
                }
                "impl" => {
                    // Reject generic `impl<T> ...` and trait impls with `where` conservatively.
                    let is_generic = tokens
                        .get(i + 1)
                        .is_some_and(|n| n.kind == TokKind::Punct('<'));
                    let mut j = i + 1;
                    let mut has_where = false;
                    while j < tokens.len() && tokens[j].kind != TokKind::Punct('{') {
                        if tokens[j].kind == TokKind::Ident && tokens[j].text(src) == "where" {
                            has_where = true;
                        }
                        j += 1;
                    }
                    if j < tokens.len() {
                        ctx_stack.push(BraceCtx::Impl {
                            is_generic: is_generic || has_where,
                        });
                        i = j + 1;
                    } else {
                        i = j;
                    }
                    pending_attrs.clear();
                    pending_const = false;
                    pending_async = false;
                    pending_vis = false;
                    pending_unsafe = false;
                    pending_extern = false;
                    continue;
                }
                "fn" => {
                    let is_cfg_test = pending_attrs
                        .iter()
                        .any(|&(s, e)| attr_is_cfg_test(&src[s..e]));
                    let has_blocker_attr = pending_attrs
                        .iter()
                        .any(|&(s, e)| attr_is_strip_blocker(&src[s..e]));
                    let fn_start = pending_attrs.first().map(|&(s, _)| s).unwrap_or(t.start);
                    let blocked =
                        pending_const || pending_async || pending_extern || has_blocker_attr;
                    let _ = (pending_vis, pending_unsafe);

                    pending_attrs.clear();
                    pending_const = false;
                    pending_async = false;
                    pending_vis = false;
                    pending_unsafe = false;
                    pending_extern = false;

                    // Expect fn name
                    let name_idx = i + 1;
                    if name_idx >= tokens.len() || tokens[name_idx].kind != TokKind::Ident {
                        i += 1;
                        continue;
                    }
                    let mut j = name_idx + 1;
                    let mut is_generic = false;
                    if j < tokens.len() && tokens[j].kind == TokKind::Punct('<') {
                        is_generic = true;
                        j = match_delim(&tokens, j, '<', '>')? + 1;
                    }
                    if j >= tokens.len() || tokens[j].kind != TokKind::Punct('(') {
                        i = j;
                        continue;
                    }
                    let params_close = match_delim(&tokens, j, '(', ')')?;
                    let has_impl_in_params = tokens[j + 1..params_close]
                        .iter()
                        .any(|tk| tk.kind == TokKind::Ident && tk.text(src) == "impl");
                    j = params_close + 1;

                    let mut has_where = false;
                    let mut has_rpit = false;
                    while j < tokens.len()
                        && tokens[j].kind != TokKind::Punct('{')
                        && tokens[j].kind != TokKind::Punct(';')
                    {
                        if tokens[j].kind == TokKind::Ident {
                            let tx = tokens[j].text(src);
                            if tx == "where" {
                                has_where = true;
                            } else if tx == "impl" {
                                has_rpit = true;
                            }
                        }
                        j += 1;
                    }
                    if j < tokens.len() && tokens[j].kind == TokKind::Punct('{') {
                        let body_close = match_delim(&tokens, j, '{', '}')?;
                        if is_cfg_test && !preserve_lines {
                            replacements.push((fn_start, tokens[body_close].end, String::new()));
                        } else if !blocked
                            && !is_generic
                            && !has_impl_in_params
                            && !has_where
                            && !has_rpit
                            && !body_has_strip_hazard(&tokens, src, j, body_close)
                        {
                            let body_start = tokens[j].start;
                            let body_end = tokens[body_close].end;
                            let rep = if preserve_lines {
                                let nl = src[body_start..body_end]
                                    .bytes()
                                    .filter(|&b| b == b'\n')
                                    .count();
                                if nl == 0 {
                                    "{ loop {} }".to_string()
                                } else {
                                    format!("{{ loop {{{}}} }}", "\n".repeat(nl))
                                }
                            } else {
                                "{ loop {} }".to_string()
                            };
                            replacements.push((body_start, body_end, rep));
                        }
                        i = body_close + 1;
                        continue;
                    }
                    if j < tokens.len() && tokens[j].kind == TokKind::Punct(';') {
                        i = j + 1;
                        continue;
                    }
                    i = j;
                    continue;
                }
                _ => {}
            }
        }

        // Any other statement/item clears pending attributes/modifiers.
        if t.kind == TokKind::Punct(';') {
            pending_attrs.clear();
            pending_const = false;
            pending_async = false;
            pending_vis = false;
            pending_unsafe = false;
            pending_extern = false;
            i += 1;
            continue;
        }
        if t.kind == TokKind::Punct('{') {
            ctx_stack.push(BraceCtx::Other);
            pending_attrs.clear();
            pending_const = false;
            pending_async = false;
            pending_vis = false;
            pending_unsafe = false;
            pending_extern = false;
            i += 1;
            continue;
        }

        pending_attrs.clear();
        pending_const = false;
        pending_async = false;
        pending_vis = false;
        pending_unsafe = false;
        pending_extern = false;
        i += 1;
    }

    if replacements.is_empty() {
        return Ok(src.to_string());
    }

    let mut out = String::with_capacity(src.len());
    let mut cursor = 0usize;
    for (start, end, rep) in replacements {
        if start < cursor {
            continue;
        }
        out.push_str(&src[cursor..start]);
        out.push_str(&rep);
        cursor = end;
    }
    out.push_str(&src[cursor..]);
    Ok(out)
}

fn collect_rs_files(dir: &Path, root: &Path, out: &mut Vec<(String, PathBuf)>) -> bool {
    let Ok(rd) = fs::read_dir(dir) else {
        return false;
    };
    for ent in rd.flatten() {
        if out.len() > MAX_CRATE_RS_FILES {
            return false;
        }
        let p = ent.path();
        if p.is_dir() {
            if !collect_rs_files(&p, root, out) {
                return false;
            }
        } else if p.extension().is_some_and(|e| e == "rs") {
            let rel = p
                .strip_prefix(root)
                .unwrap_or(&p)
                .to_string_lossy()
                .replace('\\', "/");
            out.push((rel, p));
        }
    }
    true
}

/// Compute a deterministic interface-only 128-bit SVH `(lo, hi)` for the crate compiled by `args`.
/// Returns `None` (fail closed to stock `rustc` SVH) if any `.rs` file triggers a `StripHazard`
/// or the crate exceeds `MAX_CRATE_RS_FILES`.
pub fn compute_interface_svh(args: &[String]) -> Option<(u64, u64)> {
    let root_rs = args
        .iter()
        .find(|a| a.ends_with(".rs") && Path::new(a.as_str()).is_file())?;
    let root_path = Path::new(root_rs.as_str());
    let src_dir = root_path.parent()?;
    let mut files = Vec::new();
    if !collect_rs_files(src_dir, src_dir, &mut files) || files.is_empty() {
        return None;
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));

    let mut h = Sha256::new();
    h.update_str("cargo-nitro-svh-v1");

    // Hash relevant compiler flags (excluding incremental dir).
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--extern"
            && let Some(val) = args.get(i + 1)
        {
            h.update_str("--extern");
            if let Some((name, path_str)) = val.split_once('=') {
                h.update_str(name);
                let p = Path::new(path_str);
                let dep_path = if p.with_extension("nitro-svh").is_file() {
                    p.with_extension("nitro-svh")
                } else if p.with_extension("rmeta").is_file() {
                    p.with_extension("rmeta")
                } else {
                    p.to_path_buf()
                };
                if let Ok(bytes) = fs::read(&dep_path) {
                    h.update_len(&bytes);
                } else {
                    h.update_str(path_str);
                }
            }
            i += 2;
            continue;
        }
        if matches!(
            a.as_str(),
            "--crate-name" | "--edition" | "--cfg" | "--target" | "--crate-type"
        ) {
            h.update_str(a);
            if let Some(v) = args.get(i + 1) {
                h.update_str(v);
            }
            i += 2;
            continue;
        }
        if a == "-C"
            && let Some(v) = args.get(i + 1)
            && (v.starts_with("metadata=") || v.starts_with("extra-filename="))
        {
            h.update_str("-C");
            h.update_str(v);
            i += 2;
            continue;
        }
        i += 1;
    }

    for (rel, path) in files {
        let raw = fs::read_to_string(&path).ok()?;
        let stripped = strip_concrete_bodies(&raw, false).ok()?;
        h.update_str(&rel);
        h.update_str(&stripped);
    }

    let digest = h.finalize();
    let lo = u64::from_le_bytes(digest[0..8].try_into().unwrap());
    let hi = u64::from_le_bytes(digest[8..16].try_into().unwrap());
    Some((lo, hi))
}

pub fn format_svh_hex(svh: (u64, u64)) -> String {
    format!("{:016x}{:016x}", svh.0, svh.1)
}

// Compact zero-dependency SHA-256 (FIPS 180-4) for SVH computation.
const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Sha256 {
    fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                sha_compress(&mut self.state, &block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let block: &[u8; 64] = data[..64].try_into().unwrap();
            sha_compress(&mut self.state, block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn update_len(&mut self, data: &[u8]) {
        self.update(&(data.len() as u64).to_le_bytes());
        self.update(data);
    }

    fn update_str(&mut self, s: &str) {
        self.update_len(s.as_bytes());
    }

    fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_len.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..].fill(0);
            let block = self.buf;
            sha_compress(&mut self.state, &block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        sha_compress(&mut self.state, &block);
        let mut out = [0u8; 32];
        for (i, w) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&w.to_be_bytes());
        }
        out
    }
}

fn sha_compress(state: &mut [u32; 8], block: &[u8; 64]) {
    let mut w = [0u32; 64];
    for (i, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
        w[i] = u32::from_be_bytes(*chunk);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let t1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(K[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let t2 = s0.wrapping_add(maj);
        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(t1);
        d = c;
        c = b;
        b = a;
        a = t1.wrapping_add(t2);
    }
    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
    state[5] = state[5].wrapping_add(f);
    state[6] = state[6].wrapping_add(g);
    state[7] = state[7].wrapping_add(h);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_plain_concrete_bodies_and_cfg_test() {
        let v1 = r#"
pub fn add(a: i32, b: i32) -> i32 {
    a + b
}

#[cfg(test)]
mod tests {
    #[test]
    fn t() { assert_eq!(super::add(1, 2), 3); }
}
"#;
        let v2 = r#"
pub fn add(a: i32, b: i32) -> i32 {
    let x = a.wrapping_add(1);
    let y = b.wrapping_sub(1);
    x + y
}
"#;
        let s1 = strip_concrete_bodies(v1, false).unwrap();
        let s2 = strip_concrete_bodies(v2, false).unwrap();
        assert!(s1.contains("{ loop {} }"));
        assert!(!s1.contains("mod tests"));
        assert_eq!(s1.trim(), s2.trim());
    }

    #[test]
    fn preserves_generics_inline_const_async_and_rpit() {
        let src = r#"
pub fn gen<T: Copy>(x: T) -> T { x }
#[inline]
pub fn inl(x: i32) -> i32 { x + 1 }
pub const fn cst(x: i32) -> i32 { x + 2 }
pub async fn asy(x: i32) -> i32 { x + 3 }
pub fn rpit(x: i32) -> impl core::fmt::Debug { x }
impl<T> Foo<T> {
    pub fn method(&self) -> i32 { 42 }
}
"#;
        let out = strip_concrete_bodies(src, false).unwrap();
        assert!(!out.contains("{ loop {} }"), "should not strip any: {out}");
    }

    #[test]
    fn handles_raw_strings_nested_comments_and_lifetimes() {
        let src = r##"
pub fn tricky<'a>(s: &'a str) -> &'a str { s }
pub fn raw_str() -> &'static str {
    /* outer /* nested } */ still comment */
    let _ = r#"{ not a body }"#;
    "ok"
}
"##;
        let out = strip_concrete_bodies(src, false).unwrap();
        // `tricky` is generic over lifetime `'a` -> preserved.
        assert!(out.contains("-> &'a str { s }"));
        // `raw_str` is concrete -> stripped cleanly!
        assert!(out.contains("pub fn raw_str() -> &'static str { loop {} }"));
    }

    #[test]
    fn rejects_include_macros_and_parent_path() {
        assert_eq!(
            strip_concrete_bodies("include!(\"gen.rs\");", false),
            Err(StripHazard::IncludeMacro)
        );
        assert_eq!(
            strip_concrete_bodies("const S: &str = include_str!(\"a.txt\");", false),
            Err(StripHazard::IncludeMacro)
        );
        assert_eq!(
            strip_concrete_bodies("#[path = \"../shared.rs\"] mod shared;", false),
            Err(StripHazard::ParentPathAttr)
        );
    }

    #[test]
    fn preserve_lines_keeps_newline_count() {
        let src = "pub fn f(x: i32) -> i32 {\n    let a = x;\n    let b = a + 1;\n    b\n}\n";
        let out = strip_concrete_bodies(src, true).unwrap();
        assert_eq!(
            src.bytes().filter(|&b| b == b'\n').count(),
            out.bytes().filter(|&b| b == b'\n').count()
        );
        assert!(out.contains("loop {"));
    }
}
