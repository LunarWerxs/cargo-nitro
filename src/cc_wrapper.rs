//! Preprocessor-keyed C/C++ CAS wrapper for `build.rs` (`cc-rs`) compilations.
//! Zero external dependencies. Fails closed to direct compiler execution on any
//! unsupported flag, PCH, shared PDB (`/Zi`), depfile emission, or preprocessor error.

use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::cas;
use crate::hash::Hasher;
use crate::inputs::InputGuard;
use crate::wrapper::{expand_response_files, report_not_stored};

static CC_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CompilerKind {
    Msvc,
    Gnu,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ParsedCcInvocation {
    pub kind: CompilerKind,
    pub source: PathBuf,
    pub output: PathBuf,
    /// Arguments passed to the preprocessor pass (excluding `-c`/`/c`, output, PDB, and source).
    pub pp_args: Vec<String>,
    /// Normalized compile flags included in the cache key (excluding output path).
    pub key_args: Vec<String>,
}

/// Lowercase file name; accepts Windows separators on every platform.
fn file_name_lower(path: &str) -> String {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    name.to_ascii_lowercase()
}

/// Returns `true` if `path` looks like a supported C/C++ compiler executable name.
pub(crate) fn is_cc_compiler(path: &str) -> bool {
    let fname = file_name_lower(path);
    let stem = fname.strip_suffix(".exe").unwrap_or(&fname);
    if matches!(
        stem,
        "cl" | "clang-cl" | "gcc" | "g++" | "clang" | "clang++" | "cc" | "c++"
    ) {
        return true;
    }
    stem.ends_with("-gcc")
        || stem.ends_with("-g++")
        || stem.ends_with("-clang")
        || stem.ends_with("-clang++")
}

fn compiler_kind(compiler: &str) -> CompilerKind {
    let fname = file_name_lower(compiler);
    let stem = fname.strip_suffix(".exe").unwrap_or(&fname);
    if matches!(stem, "cl" | "clang-cl") {
        CompilerKind::Msvc
    } else {
        CompilerKind::Gnu
    }
}

fn is_c_source(arg: &str) -> bool {
    let lower = arg.to_ascii_lowercase();
    lower.ends_with(".c")
        || lower.ends_with(".cc")
        || lower.ends_with(".cpp")
        || lower.ends_with(".cxx")
}

fn is_flag(arg: &str, name: &str) -> bool {
    arg == format!("-{name}") || arg == format!("/{name}")
}

fn strip_flag_prefix<'a>(arg: &'a str, name: &str) -> Option<&'a str> {
    arg.strip_prefix(&format!("-{name}"))
        .or_else(|| arg.strip_prefix(&format!("/{name}")))
}

/// Parse a C/C++ compiler invocation into a cacheable single-TU compile job,
/// or return `None` to fail closed to direct passthrough.
pub(crate) fn parse_cc_invocation(
    compiler: &str,
    raw_args: &[String],
) -> Option<ParsedCcInvocation> {
    let kind = compiler_kind(compiler);
    let expanded = expand_response_files(raw_args);
    let args: &[String] = &expanded;

    let mut has_compile_only = false;
    let mut sources: Vec<String> = Vec::new();
    let mut output_raw: Option<String> = None;
    let mut pp_args: Vec<String> = Vec::new();
    let mut key_args: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let lower = a.to_ascii_lowercase();

        // Fail closed on non-cacheable flags: PCH, shared PDB (`/Zi`), preprocess-only,
        // GNU depfile emission (never MSVC `/MD` or `-MD`, which selects the DLL CRT!),
        // and link-only modes.
        if is_flag(a, "E")
            || is_flag(a, "EP")
            || is_flag(a, "P")
            || is_flag(a, "Zi")
            || is_flag(a, "ZI")
            || is_flag(a, "Yc")
            || is_flag(a, "Yu")
            || lower.starts_with("/yc")
            || lower.starts_with("-yc")
            || lower.starts_with("/yu")
            || lower.starts_with("-yu")
            || lower.starts_with("/zi")
            || lower.starts_with("-zi")
            || lower.starts_with("/showincludes")
            || lower.starts_with("-showincludes")
            || (kind == CompilerKind::Gnu
                && (a == "-M"
                    || a == "-MM"
                    || a == "-MD"
                    || a == "-MMD"
                    || a == "-MF"
                    || a == "-MT"
                    || a == "-MQ"))
        {
            return None;
        }

        // Compile-only flag
        if is_flag(a, "c") {
            has_compile_only = true;
            key_args.push("-c".to_string());
            i += 1;
            continue;
        }

        // Output object path
        if kind == CompilerKind::Msvc {
            if let Some(val) = strip_flag_prefix(a, "Fo") {
                let raw_val = if val.is_empty() {
                    i += 1;
                    args.get(i)?.as_str()
                } else {
                    val.strip_prefix(':').unwrap_or(val)
                };
                output_raw = Some(raw_val.to_string());
                i += 1;
                continue;
            }
            // Strip `/Fd...` (only relevant with PDB; `/Z7` embeds debug info in `.obj`).
            if strip_flag_prefix(a, "Fd").is_some() {
                i += 1;
                continue;
            }
            if is_flag(a, "nologo") {
                i += 1;
                continue;
            }
        } else {
            if a == "-o" {
                let val = args.get(i + 1)?;
                output_raw = Some(val.clone());
                i += 2;
                continue;
            }
            if let Some(val) = a.strip_prefix("-o")
                && !val.is_empty()
            {
                output_raw = Some(val.to_string());
                i += 1;
                continue;
            }
        }

        // Flags that take a separate argument (keep together so the value isn't mistaken for a source file).
        if matches!(
            a.as_str(),
            "-I" | "/I" | "-D" | "/D" | "-U" | "/U" | "-isystem" | "-include" | "-x" | "-target"
        ) {
            let val = args.get(i + 1)?;
            pp_args.push(a.clone());
            pp_args.push(val.clone());
            key_args.push(a.clone());
            key_args.push(val.clone());
            i += 2;
            continue;
        }

        if !a.starts_with('-')
            // `/x` is a flag for MSVC, but clang-cl on Unix is also given absolute paths.
            && !(kind == CompilerKind::Msvc
                && a.starts_with('/')
                && (cfg!(windows) || !Path::new(a).is_file()))
            && is_c_source(a)
        {
            sources.push(a.clone());
            i += 1;
            continue;
        }

        pp_args.push(a.clone());
        key_args.push(a.clone());
        i += 1;
    }

    if !has_compile_only || sources.len() != 1 {
        return None;
    }
    let out_str = output_raw?;
    let src_path = PathBuf::from(&sources[0]);
    if !src_path.is_file() {
        return None;
    }

    let output = if out_str.ends_with('\\') || out_str.ends_with('/') {
        let stem = src_path.file_stem()?.to_string_lossy();
        let ext = if kind == CompilerKind::Msvc {
            "obj"
        } else {
            "o"
        };
        PathBuf::from(&out_str).join(format!("{stem}.{ext}"))
    } else {
        PathBuf::from(&out_str)
    };

    Some(ParsedCcInvocation {
        kind,
        source: src_path,
        output,
        pp_args,
        key_args,
    })
}

fn compiler_identity(compiler: &str) -> String {
    let p = Path::new(compiler);
    let resolved = if p.is_file() {
        p.to_path_buf()
    } else if let Some(paths) = std::env::var_os("PATH") {
        let mut found = None;
        for dir in std::env::split_paths(&paths) {
            let cand = dir.join(compiler);
            if cand.is_file() {
                found = Some(cand);
                break;
            }
            if cfg!(windows) {
                let cand_exe = dir.join(format!("{compiler}.exe"));
                if cand_exe.is_file() {
                    found = Some(cand_exe);
                    break;
                }
            }
        }
        found.unwrap_or_else(|| p.to_path_buf())
    } else {
        p.to_path_buf()
    };

    let meta = fs::metadata(&resolved).ok();
    let len = meta.as_ref().map(|m| m.len()).unwrap_or(0);
    let mtime = meta
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{}|{len}|{mtime}", resolved.to_string_lossy())
}

fn cc_entry_dir(cas_dir: &Path, key: &str) -> PathBuf {
    let prefix = if key.len() >= 2 { &key[..2] } else { "00" };
    cas_dir.join("cc").join(prefix).join(key)
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn normalize_cc_text(raw: &[u8]) -> Vec<u8> {
    let mut out_dir = std::env::var("OUT_DIR").ok().filter(|s| !s.is_empty());
    let mut tgt_dir = std::env::var("CARGO_TARGET_DIR")
        .ok()
        .filter(|s| !s.is_empty());
    if out_dir.is_none() && tgt_dir.is_none() {
        return raw.to_vec();
    }
    let Ok(s) = std::str::from_utf8(raw) else {
        return raw.to_vec();
    };
    let mut res = s.to_string();
    if let Some(od) = out_dir.take() {
        let trimmed = cas::strip_windows_verbatim(od.trim_end_matches(['\\', '/']));
        if !trimmed.is_empty() {
            res = res.replace(&trimmed.replace('\\', "/"), "<CC_OUT>");
            res = res.replace(&trimmed.replace('/', "\\"), "<CC_OUT>");
        }
    }
    if let Some(td) = tgt_dir.take() {
        let trimmed = cas::strip_windows_verbatim(td.trim_end_matches(['\\', '/']));
        if !trimmed.is_empty() {
            res = res.replace(&trimmed.replace('\\', "/"), "<CC_TARGET>");
            res = res.replace(&trimmed.replace('/', "\\"), "<CC_TARGET>");
        }
    }
    res.into_bytes()
}

/// Absolute paths of every file named by the line markers (`#line 1 "x"`, `# 1 "x"`) of a
/// preprocessor run, or `None` if there are no markers.
pub(crate) fn preprocessed_files(pp: &[u8]) -> Option<Vec<String>> {
    let cwd = std::env::current_dir().ok()?;
    let mut raw_names: BTreeSet<&[u8]> = BTreeSet::new();
    for line in pp.split(|&b| b == b'\n') {
        let line = line.trim_ascii_start();
        let Some(rest) = line.strip_prefix(b"#") else {
            continue;
        };
        let rest = rest
            .strip_prefix(b"line")
            .unwrap_or(rest)
            .trim_ascii_start();
        if !rest.first().is_some_and(u8::is_ascii_digit) {
            continue;
        }
        let open = rest.iter().position(|&b| b == b'"');
        let close = rest.iter().rposition(|&b| b == b'"');
        if let (Some(a), Some(b)) = (open, close)
            && a < b
        {
            raw_names.insert(&rest[a + 1..b]);
        }
    }
    let files: Vec<String> = raw_names
        .into_iter()
        .map(|n| String::from_utf8_lossy(n).replace("\\\\", "\\"))
        // `<built-in>` and the working-directory marker of `-g` are not files.
        .filter(|n| !n.starts_with('<') && !n.ends_with("//"))
        .map(|n| cas::normalize_lexical(&cwd.join(n).to_string_lossy()))
        .collect();
    (!files.is_empty()).then_some(files)
}

fn exec_passthrough(compiler: &str, args: &[String]) -> i32 {
    match Command::new(compiler).args(args).status() {
        Ok(s) => s.code().unwrap_or(1),
        Err(e) => {
            eprintln!("cargo-nitro: failed to run {compiler}: {e}");
            1
        }
    }
}

fn record_cc_stat(kind: &str, src: &Path) {
    if let Ok(path) = std::env::var("CARGO_NITRO_STATS_FILE")
        && !path.trim().is_empty()
    {
        let name = src.file_name().and_then(|s| s.to_str()).unwrap_or("?");
        if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(f, "{kind} {name}");
        }
    }
}

pub fn run_cc_wrapper(args: &[String]) -> i32 {
    if args.is_empty() {
        eprintln!("cargo-nitro --cc-wrapper: missing compiler command");
        return 2;
    }
    let compiler = &args[0];
    let cc_args = &args[1..];

    if std::env::var("CARGO_NITRO_DISABLE").as_deref() == Ok("1")
        || std::env::var("CARGO_NITRO_CC_CACHE").as_deref() == Ok("0")
    {
        return exec_passthrough(compiler, cc_args);
    }

    let log_on = std::env::var("CARGO_NITRO_LOG").as_deref() == Ok("1");
    let Some(parsed) = parse_cc_invocation(compiler, cc_args) else {
        if log_on {
            eprintln!("[cargo-nitro] CC-PASS {compiler} (unparsed or non-cacheable flags)");
        }
        return exec_passthrough(compiler, cc_args);
    };

    let guard = InputGuard::new();
    // Run preprocessor pass. On any error, fail closed to the real compiler so diagnostics match verbatim.
    let mut pp_cmd = Command::new(compiler);
    if parsed.kind == CompilerKind::Msvc {
        pp_cmd.arg("/nologo").arg("/E");
    } else {
        pp_cmd.arg("-E");
    }
    pp_cmd.args(&parsed.pp_args).arg(&parsed.source);
    let pp_out = match pp_cmd.output() {
        Ok(o) if o.status.success() => o,
        Ok(o) => {
            if log_on {
                eprintln!(
                    "[cargo-nitro] CC-PASS {compiler} (preprocessor exit {})",
                    o.status.code().unwrap_or(-1)
                );
            }
            return exec_passthrough(compiler, cc_args);
        }
        Err(e) => {
            if log_on {
                eprintln!("[cargo-nitro] CC-PASS {compiler} (preprocessor spawn error: {e})");
            }
            return exec_passthrough(compiler, cc_args);
        }
    };

    let target_hint = std::env::var_os("OUT_DIR")
        .map(PathBuf::from)
        .or_else(|| parsed.output.parent().map(PathBuf::from));
    let cas_dir = cas::default_cas_dir(target_hint.as_deref());

    let mut h = Hasher::new();
    h.update_str("cargo-nitro-cc-v2");
    h.update_str(&compiler_identity(compiler));
    for a in &parsed.key_args {
        let norm = normalize_cc_text(a.as_bytes());
        h.update_len_prefixed(&norm);
    }
    let norm_pp = normalize_cc_text(&pp_out.stdout);
    h.update_len_prefixed(&norm_pp);
    let cc_key = h.finalize_hex();

    let edir = cc_entry_dir(&cas_dir, &cc_key);
    let obj_cached = edir.join("out.obj");
    let src_label = parsed
        .source
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("?");

    if obj_cached.is_file() && cas::hard_link_or_copy(&obj_cached, &parsed.output).is_ok() {
        if let Ok(out) = fs::read(edir.join("stdout.bin")) {
            let _ = io::stdout().write_all(&out);
        }
        if let Ok(err) = fs::read(edir.join("stderr.bin")) {
            let _ = io::stderr().write_all(&err);
        }
        let _ = fs::write(edir.join(".last_used"), format!("{}\n", now_unix_secs()));
        if log_on {
            eprintln!("[cargo-nitro] CC-HIT  {src_label}");
        }
        record_cc_stat("CC-HIT", &parsed.source);
        return 0;
    }

    // Cache miss: run real compiler, capture stdout/stderr, forward them, and store `.obj`.
    let out = match Command::new(compiler).args(cc_args).output() {
        Ok(o) => o,
        Err(e) => {
            eprintln!("cargo-nitro: failed to run {compiler}: {e}");
            return 1;
        }
    };
    let _ = io::stdout().write_all(&out.stdout);
    let _ = io::stderr().write_all(&out.stderr);
    if !out.status.success() {
        return out.status.code().unwrap_or(1);
    }

    // The key describes what the preprocessor pass read; the compiler read it all once more.
    let proof = preprocessed_files(&pp_out.stdout)
        .ok_or_else(|| "sources are unknown or were moved".to_string())
        .and_then(|files| guard.verify(&files));
    if let Err(why) = proof {
        report_not_stored(Some(src_label), &why);
        if log_on {
            eprintln!("[cargo-nitro] CC-MISS {src_label}");
        }
        record_cc_stat("CC-MISS", &parsed.source);
        return 0;
    }

    if parsed.output.is_file()
        && let Some(parent) = edir.parent()
    {
        let _ = fs::create_dir_all(parent);
        let stage = parent.join(format!(
            ".tmp-{}-{}",
            std::process::id(),
            CC_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        if fs::create_dir_all(&stage).is_ok()
            && cas::hard_link_or_copy(&parsed.output, &stage.join("out.obj")).is_ok()
        {
            let _ = fs::write(stage.join("stdout.bin"), &out.stdout);
            let _ = fs::write(stage.join("stderr.bin"), &out.stderr);
            let _ = fs::write(stage.join(".last_used"), format!("{}\n", now_unix_secs()));
            if !edir.exists() {
                if fs::rename(&stage, &edir).is_err() {
                    let _ = fs::remove_dir_all(&stage);
                }
            } else {
                let _ = fs::remove_dir_all(&stage);
            }
        } else {
            let _ = fs::remove_dir_all(&stage);
        }
        if log_on {
            eprintln!("[cargo-nitro] CC-MISS {src_label}");
        }
        record_cc_stat("CC-MISS", &parsed.source);
    }

    0
}

#[cfg(test)]
mod tests {
    use super::preprocessed_files;

    #[test]
    fn line_markers_name_the_files() {
        let pp = b"#line 1 \"C:\\\\x\\\\a.c\"\r\nint a;\r\n#pragma once\n# 1 \"<built-in>\"\n\
                   # 1 \"/home/me//\"\n# 7 \"/usr/inc/b.h\" 1 3\n";
        let files = preprocessed_files(pp).unwrap();
        assert_eq!(files.len(), 2, "{files:?}");
        assert!(files.iter().any(|f| f.ends_with("/usr/inc/b.h")));
        assert!(files.iter().any(|f| f.ends_with("a.c")));
        assert_eq!(preprocessed_files(b"int a;\n"), None);
    }
}
