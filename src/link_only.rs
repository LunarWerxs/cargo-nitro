//! `-Z no-link` / `-Z link-only` fast-path caching for dev binary targets under
//! `CARGO_NITRO_EARLY_CUTOFF=1`.
//!
//! Splits binary compilation into:
//! 1. Compile phase (`rustc -Z no-link`): emits `<stem>.rlink`, `*.rcgu.o`, and `<stem>.d`,
//!    keyed by upstream interface hashes (`.nitro-svh` -> `.rmeta`) rather than `.rlib` bytes.
//! 2. Link phase (`rustc -Z link-only <stem>.rlink`): always links against the current upstream
//!    `.rlib`s so concrete body edits in dependencies never ship stale code.
//!
//! Storage layout under `<cas_dir>/rlink/<p2>/<compile_key>/<dep_sig>/`:
//!   rlink_name.txt  (file name of the `.rlink` inside `out_dir`)
//!   manifest.tsv    (norm_key \t sha256 \t size \t is_depfile)
//!   deps.txt        (sorted normalized input file paths recorded from `.d`)
//!   env_deps.txt    (optional encoded `# env-dep:` records)
//!   stdout.bin
//!   stderr.bin
//!   .last_used
//!   art/<idx>       (hard-linked `.rlink`, `*.rcgu.o`, and normalized `.d` depfile)

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::cas::{self, ArtifactSpec};
use crate::depfile;
use crate::hash::{self, Hasher};
use crate::wrapper;

const LAST_USED_TOUCH_INTERVAL_SECS: u64 = 300;
const CACHEDIR_TAG_CONTENT: &[u8] =
    b"Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by cargo-nitro.\n";

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Inputs required to attempt a cached `-Z no-link` / `-Z link-only` binary build.
pub(crate) struct LinkOnlyRequest<'a> {
    pub effective_rustc: &'a str,
    pub rustc_ver: &'a str,
    pub final_args: &'a [String],
    pub key_args: &'a [String],
    pub cas_dir: &'a Path,
    pub target_root: &'a Path,
    pub out_dir: &'a Path,
}

/// Returns `true` when the rustc invocation is eligible for the `-Z no-link` / `-Z link-only`
/// fast path:
/// - `--crate-type` is absent (defaults to `bin`) or contains only `bin`.
/// - No `-C lto=...` (except `off`/`no`/`false`) and no `-C linker-plugin-lto`.
/// - `--emit` includes `link`.
/// - Neither `-Z link-only` nor `-Z no-link` is already present.
/// - Contains a valid `--out-dir`, `--crate-name`, and a `.rs` input file.
pub(crate) fn is_link_only_eligible(args: &[String]) -> bool {
    let mut crate_types: Vec<&str> = Vec::new();
    let mut has_emit_link = false;
    let mut has_out_dir = false;
    let mut has_crate_name = false;
    let mut has_rs_input = false;

    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--crate-type" {
            if let Some(v) = args.get(i + 1) {
                crate_types.extend(v.split(',').filter(|s| !s.is_empty()));
                i += 2;
                continue;
            }
            return false;
        }
        if let Some(v) = a.strip_prefix("--crate-type=") {
            crate_types.extend(v.split(',').filter(|s| !s.is_empty()));
            i += 1;
            continue;
        }
        if a == "--emit" {
            if let Some(v) = args.get(i + 1) {
                if v.split(',').any(|p| p == "link") {
                    has_emit_link = true;
                }
                i += 2;
                continue;
            }
            return false;
        }
        if let Some(v) = a.strip_prefix("--emit=") {
            if v.split(',').any(|p| p == "link") {
                has_emit_link = true;
            }
            i += 1;
            continue;
        }
        if a == "--out-dir" {
            if let Some(v) = args.get(i + 1) {
                if !v.is_empty() {
                    has_out_dir = true;
                }
                i += 2;
                continue;
            }
            return false;
        }
        if let Some(v) = a.strip_prefix("--out-dir=") {
            if !v.is_empty() {
                has_out_dir = true;
            }
            i += 1;
            continue;
        }
        if a == "--crate-name" {
            if let Some(v) = args.get(i + 1) {
                if !v.is_empty() && v != "___" {
                    has_crate_name = true;
                }
                i += 2;
                continue;
            }
            return false;
        }
        if let Some(v) = a.strip_prefix("--crate-name=") {
            if !v.is_empty() && v != "___" {
                has_crate_name = true;
            }
            i += 1;
            continue;
        }
        if a == "-C" {
            if let Some(v) = args.get(i + 1) {
                if is_disallowed_codegen_flag(v) {
                    return false;
                }
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if let Some(v) = a.strip_prefix("-C") {
            if is_disallowed_codegen_flag(v) {
                return false;
            }
            i += 1;
            continue;
        }
        if a == "-Z" {
            if let Some(v) = args.get(i + 1) {
                if is_link_only_or_no_link(v) {
                    return false;
                }
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if let Some(v) = a.strip_prefix("-Z") {
            if is_link_only_or_no_link(v) {
                return false;
            }
            i += 1;
            continue;
        }
        if !a.starts_with('-') && a.ends_with(".rs") {
            has_rs_input = true;
        }
        i += 1;
    }

    if !crate_types.is_empty() && crate_types.iter().any(|ct| *ct != "bin") {
        return false;
    }
    has_emit_link && has_out_dir && has_crate_name && has_rs_input
}

fn is_disallowed_codegen_flag(val: &str) -> bool {
    if val == "linker-plugin-lto" || val.starts_with("linker-plugin-lto=") {
        return true;
    }
    if let Some(lto_val) = val.strip_prefix("lto=") {
        let lower = lto_val.to_ascii_lowercase();
        if !matches!(lower.as_str(), "off" | "no" | "false") {
            return true;
        }
    } else if val == "lto" {
        return true;
    }
    false
}

fn is_link_only_or_no_link(val: &str) -> bool {
    val == "link-only"
        || val.starts_with("link-only=")
        || val == "no-link"
        || val.starts_with("no-link=")
}

/// Compute the compile-phase cache key for `-Z no-link` artifacts.
///
/// For `--extern name=path`, hashes `p.with_extension("nitro-svh")` if it exists, else
/// `p.with_extension("rmeta")` if it exists, else `p` — never upstream `.rlib` bytes when an
/// interface artifact is available, so body-only upstream edits still hit.
pub(crate) fn compute_compile_key(
    rustc_ver: &str,
    args: &[String],
    target_root: &Path,
    out_dir: &Path,
) -> io::Result<String> {
    let mut h = Hasher::new();
    h.update_str("cargo-nitro-rlink-v1");
    h.update_str(rustc_ver);

    let expanded = wrapper::expand_response_files(args);
    let args: &[String] = &expanded;

    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        // Skip incremental dir flag since clean-target builds differ here.
        if a == "-C"
            && args
                .get(i + 1)
                .is_some_and(|v| v.starts_with("incremental="))
        {
            i += 2;
            continue;
        }
        if a.starts_with("-Cincremental=") {
            i += 1;
            continue;
        }
        // Normalize `--emit` ordering so equivalent invocations share a key.
        if a == "--emit"
            && let Some(val) = args.get(i + 1)
        {
            h.update_str("--emit");
            h.update_str(&normalize_emit(val));
            i += 2;
            continue;
        }
        if let Some(val) = a.strip_prefix("--emit=") {
            h.update_str("--emit");
            h.update_str(&normalize_emit(val));
            i += 1;
            continue;
        }
        if a == "--extern"
            && let Some(val) = args.get(i + 1)
        {
            hash_extern_arg(&mut h, val, target_root, out_dir)?;
            i += 2;
            continue;
        }
        if let Some(val) = a.strip_prefix("--extern=") {
            hash_extern_arg(&mut h, val, target_root, out_dir)?;
            i += 1;
            continue;
        }
        h.update_str(&norm_arg(a, target_root, out_dir));
        i += 1;
    }

    // Hash relevant environment variables deterministically (case-normalized on Windows).
    let mut env_map: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in std::env::vars() {
        let key = if cfg!(windows) {
            k.to_ascii_uppercase()
        } else {
            k
        };
        if key.starts_with("CARGO_FEATURE_")
            || key.starts_with("CARGO_CFG_")
            || key.starts_with("CARGO_PKG_")
            || key == "RUSTFLAGS"
            || key == "CARGO_ENCODED_RUSTFLAGS"
            || key == "OPT_LEVEL"
            || key == "DEBUG"
            || key == "PROFILE"
            || key == "TARGET"
            || key == "HOST"
            || key == "CARGO_NITRO_EARLY_CUTOFF"
            || key == "CARGO_NITRO_MIR_OPT0"
        {
            env_map.insert(key, cas::norm_path(&v, target_root, out_dir));
        }
    }
    for (k, v) in env_map {
        h.update_str(&k);
        h.update_str(&v);
    }

    // Hash all files inside OUT_DIR completely (name + full SHA-256 bytes).
    if let Ok(cargo_out) = std::env::var("OUT_DIR") {
        let p = Path::new(&cargo_out);
        if p.is_dir() {
            h.update_str("<ENV_OUT_DIR>");
            hash_dir_recursive(p, p, &mut h)?;
        }
    }

    Ok(h.finalize_hex())
}

fn hash_extern_arg(
    h: &mut Hasher,
    val: &str,
    target_root: &Path,
    out_dir: &Path,
) -> io::Result<()> {
    h.update_str("--extern");
    if let Some((name, path_str)) = val.split_once('=') {
        h.update_str(name);
        let p = Path::new(path_str);
        // Prefer interface-only `.nitro-svh`, then `.rmeta`, else fall back to `p`.
        let svh = p.with_extension("nitro-svh");
        let rmeta = p.with_extension("rmeta");
        let hash_path = if svh.is_file() {
            svh
        } else if rmeta.is_file() {
            rmeta
        } else {
            p.to_path_buf()
        };
        if hash_path.is_file() {
            let len = h.update_file(&hash_path)?;
            h.update(&len.to_le_bytes());
        } else {
            h.update_str(&cas::norm_path(path_str, target_root, out_dir));
        }
    } else {
        h.update_str(val);
    }
    Ok(())
}

fn normalize_emit(val: &str) -> String {
    let parts: BTreeSet<&str> = val.split(',').filter(|s| !s.is_empty()).collect();
    let mut out = String::new();
    for (idx, p) in parts.into_iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str(p);
    }
    out
}

fn norm_arg(a: &str, target_root: &Path, out_dir: &Path) -> String {
    if let Some((prefix, val)) = a.split_once('=') {
        format!("{prefix}={}", cas::norm_path(val, target_root, out_dir))
    } else {
        cas::norm_path(a, target_root, out_dir)
    }
}

fn hash_dir_recursive(root: &Path, dir: &Path, h: &mut Hasher) -> io::Result<()> {
    let mut entries: Vec<_> = fs::read_dir(dir)?.filter_map(|e| e.ok()).collect();
    entries.sort_by_key(|e| e.file_name());
    for ent in entries {
        let p = ent.path();
        let rel = p
            .strip_prefix(root)
            .unwrap_or(&p)
            .to_string_lossy()
            .replace('\\', "/");
        if p.is_dir() {
            hash_dir_recursive(root, &p, h)?;
        } else if p.is_file() {
            h.update_str(&rel);
            let len = h.update_file(&p)?;
            h.update(&len.to_le_bytes());
        }
    }
    Ok(())
}

/// Build clean arguments for the `-Z link-only <rlink_path>` invocation.
///
/// Preserves `-L`, `--extern`, `--out-dir`, `-C` (except `incremental=`), `--crate-name`,
/// `--crate-type`, `--target`, `--edition`, `--error-format`, `--json`, `--color`, and
/// `--cap-lints` flags while dropping the `.rs` source path, `--emit=...`, `-C incremental=...`,
/// `-Z no-link`, and `-Z link-only`.
pub(crate) fn build_link_only_args(orig_args: &[String], rlink_path: &Path) -> Vec<String> {
    let expanded = wrapper::expand_response_files(orig_args);
    let args: &[String] = &expanded;

    let mut out = Vec::with_capacity(args.len() + 3);
    out.push("-Z".to_string());
    out.push("link-only".to_string());
    out.push(rlink_path.to_string_lossy().into_owned());

    const VALUE_FLAGS: &[&str] = &[
        "-L",
        "--extern",
        "--out-dir",
        "-C",
        "--crate-name",
        "--crate-type",
        "--target",
        "--edition",
        "--error-format",
        "--json",
        "--color",
        "--cap-lints",
    ];

    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        // Drop `-Z no-link` and `-Z link-only` (both split and attached forms).
        if a == "-Z" {
            i += 2;
            continue;
        }
        if a.starts_with("-Z") {
            i += 1;
            continue;
        }
        // Drop `--emit` (split and `=` forms).
        if a == "--emit" {
            i += 2;
            continue;
        }
        if a.starts_with("--emit=") {
            i += 1;
            continue;
        }
        // Drop `-C incremental=...`.
        if a == "-C" {
            if let Some(val) = args.get(i + 1) {
                if !val.starts_with("incremental=") {
                    out.push(a.clone());
                    out.push(val.clone());
                }
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if let Some(rest) = a.strip_prefix("-C") {
            if !rest.starts_with("incremental=") {
                out.push(a.clone());
            }
            i += 1;
            continue;
        }
        // Preserve `-L` attached forms (e.g. `-Ldependency=...`).
        if a.starts_with("-L") && a != "-L" {
            out.push(a.clone());
            i += 1;
            continue;
        }
        // Preserve recognized two-token value flags.
        if VALUE_FLAGS.contains(&a.as_str()) {
            if let Some(val) = args.get(i + 1) {
                out.push(a.clone());
                out.push(val.clone());
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        // Preserve recognized `--flag=value` forms.
        if let Some((flag, _)) = a.split_once('=')
            && VALUE_FLAGS.contains(&flag)
        {
            out.push(a.clone());
            i += 1;
            continue;
        }
        // Drop `.rs` source input and any other unrecognized flags.
        i += 1;
    }

    out
}

/// Attempt to build a binary via cached `-Z no-link` + `-Z link-only`.
///
/// Returns `Some(0)` on link-only HIT or MISS success, `Some(code)` when compilation itself
/// fails (preserving exact diagnostics), or `None` when disabled, ineligible, or unable to
/// complete the fast path so the caller can fail closed to a normal full compile.
pub(crate) fn try_link_only_build(req: &LinkOnlyRequest<'_>) -> Option<i32> {
    if std::env::var("CARGO_NITRO_DISABLE").as_deref() == Ok("1")
        || std::env::var("CARGO_NITRO_LINK_ONLY").as_deref() == Ok("0")
    {
        return None;
    }

    let crate_name = find_flag_value(req.key_args, "--crate-name")?;
    let stem = compute_crate_stem(req.key_args, crate_name);
    let compile_key =
        compute_compile_key(req.rustc_ver, req.key_args, req.target_root, req.out_dir).ok()?;
    let norm_fn = |p: &str| cas::norm_path(p, req.target_root, req.out_dir);

    // 1. HIT path: restore `.rlink`, `*.rcgu.o`, and `.d`, then run `-Z link-only`.
    if let Some((entry_dir, restored_rlink, _stdout, _stderr)) = find_and_restore_rlink(
        req.cas_dir,
        &compile_key,
        req.target_root,
        req.out_dir,
        norm_fn,
    ) {
        let link_args = build_link_only_args(req.final_args, &restored_rlink);
        if run_rustc_streaming(req.effective_rustc, &link_args).0 == 0 {
            touch_last_used(&entry_dir);
            if std::env::var("CARGO_NITRO_LOG").as_deref() == Ok("1") {
                eprintln!("[cargo-nitro] LINK-ONLY {crate_name}");
            }
            record_stat("LINK-ONLY", crate_name);
            return Some(0);
        }
        // Fail closed on any link-only failure so caller falls back to normal compile.
        return None;
    }

    // 2. MISS path: snapshot existing `.rcgu.o` files in `out_dir`, run `-Z no-link`.
    let pre_rcgu = snapshot_rcgu_objects(req.out_dir);

    let mut no_link_args: Vec<String> = req.final_args.to_vec();
    no_link_args.push("-Z".to_string());
    no_link_args.push("no-link".to_string());

    let (code, captured_stdout, captured_stderr) =
        run_rustc_streaming(req.effective_rustc, &no_link_args);
    if code != 0 {
        return Some(code);
    }

    let rlink_path = req.out_dir.join(format!("{stem}.rlink"));
    if !rlink_path.is_file() {
        return None;
    }

    let post_rcgu = snapshot_rcgu_objects(req.out_dir);
    let mut rcgu_files: Vec<PathBuf> = post_rcgu.difference(&pre_rcgu).cloned().collect();
    if rcgu_files.is_empty() {
        // Fallback: match `<crate_name>.` prefix if files already existed from a prior build.
        let prefix = format!("{crate_name}.");
        rcgu_files = post_rcgu
            .into_iter()
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(&prefix))
            })
            .collect();
    }
    rcgu_files.sort();

    let depfile_path = req.out_dir.join(format!("{stem}.d"));
    let mut deps = Vec::new();
    let mut env_deps = Vec::new();
    if depfile_path.is_file()
        && let Ok(content) = fs::read_to_string(&depfile_path)
    {
        deps = depfile::existing_dep_files(&depfile_path, &content);
        env_deps = depfile::parse_env_deps(&content);
    }

    // Always include the crate root source file even if `.d` wasn't emitted.
    if let Some(src) = req
        .key_args
        .iter()
        .find(|a| !a.starts_with('-') && a.ends_with(".rs") && Path::new(a.as_str()).is_file())
    {
        let src_path = Path::new(src.as_str());
        let resolved = if src_path.is_absolute() {
            src_path.to_path_buf()
        } else if let Ok(cwd) = std::env::current_dir() {
            cwd.join(src_path)
        } else {
            src_path.to_path_buf()
        };
        let norm_src = cas::normalize_lexical(&resolved.to_string_lossy());
        if !deps.contains(&norm_src) {
            deps.push(norm_src);
            deps.sort();
        }
    }

    let mut artifacts = Vec::with_capacity(rcgu_files.len() + 2);
    artifacts.push(ArtifactSpec {
        norm_key: cas::norm_path(&rlink_path.to_string_lossy(), req.target_root, req.out_dir),
        path: rlink_path.clone(),
        is_depfile: false,
    });
    for obj in rcgu_files {
        artifacts.push(ArtifactSpec {
            norm_key: cas::norm_path(&obj.to_string_lossy(), req.target_root, req.out_dir),
            path: obj,
            is_depfile: false,
        });
    }
    if depfile_path.is_file() {
        artifacts.push(ArtifactSpec {
            norm_key: cas::norm_path(
                &depfile_path.to_string_lossy(),
                req.target_root,
                req.out_dir,
            ),
            path: depfile_path,
            is_depfile: true,
        });
    }

    if !deps.is_empty()
        && let Some(dep_sig) = cas::hash_dep_list(&deps, norm_fn)
    {
        let norm_deps: Vec<String> = deps.iter().map(|p| norm_fn(p)).collect();
        let rlink_name = format!("{stem}.rlink");
        let _ = store_rlink_entry(&StoreRlinkRequest {
            cas_dir: req.cas_dir,
            compile_key: &compile_key,
            dep_sig: &dep_sig,
            rlink_name: &rlink_name,
            norm_deps: &norm_deps,
            env_deps: &env_deps,
            artifacts: &artifacts,
            stdout: &captured_stdout,
            stderr: &captured_stderr,
            target_root: req.target_root,
            out_dir: req.out_dir,
        });
    }

    // 3. Emit the final executable via `-Z link-only`.
    let link_args = build_link_only_args(req.final_args, &rlink_path);
    if run_rustc_streaming(req.effective_rustc, &link_args).0 == 0 {
        return Some(0);
    }
    None
}

fn rlink_key_dir(cas_dir: &Path, compile_key: &str) -> PathBuf {
    let prefix = if compile_key.len() >= 2 {
        &compile_key[..2]
    } else {
        "00"
    };
    cas_dir.join("rlink").join(prefix).join(compile_key)
}

fn find_and_restore_rlink(
    cas_dir: &Path,
    compile_key: &str,
    target_root: &Path,
    out_dir: &Path,
    norm_fn: impl Fn(&str) -> String,
) -> Option<(PathBuf, PathBuf, Vec<u8>, Vec<u8>)> {
    let kdir = rlink_key_dir(cas_dir, compile_key);
    let rd = fs::read_dir(&kdir).ok()?;

    for ent in rd.flatten() {
        let edir = ent.path();
        if !edir.is_dir() {
            continue;
        }
        let dep_sig = ent.file_name().to_string_lossy().to_string();
        if dep_sig.starts_with(".tmp-") {
            continue;
        }
        let rlink_name = match fs::read_to_string(edir.join("rlink_name.txt")) {
            Ok(s) => {
                let t = s.trim().to_string();
                if t.is_empty() {
                    continue;
                }
                t
            }
            Err(_) => continue,
        };
        let deps_txt = match fs::read_to_string(edir.join("deps.txt")) {
            Ok(s) => s,
            Err(_) => continue,
        };
        let deps: Vec<String> = deps_txt
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| denorm_path(l, target_root, out_dir))
            .collect();
        let Some(current_sig) = cas::hash_dep_list(&deps, &norm_fn) else {
            continue;
        };
        if current_sig != dep_sig {
            continue;
        }
        let env_deps_path = edir.join("env_deps.txt");
        if env_deps_path.is_file() {
            let Ok(raw_env) = fs::read_to_string(&env_deps_path) else {
                continue;
            };
            let recorded_env = depfile::decode_env_deps(&raw_env);
            if !env_deps_match(&recorded_env, target_root, out_dir) {
                continue;
            }
        }
        let manifest = match fs::read_to_string(edir.join("manifest.tsv")) {
            Ok(s) => s,
            Err(_) => continue,
        };

        let strict_verify = std::env::var("CARGO_NITRO_STRICT_VERIFY").as_deref() == Ok("1");
        let mut ok = true;
        for (idx, line) in manifest.lines().enumerate() {
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() != 4 {
                ok = false;
                break;
            }
            let norm_key = parts[0];
            let expected_hash = parts[1];
            let Ok(expected_size) = parts[2].parse::<u64>() else {
                ok = false;
                break;
            };
            let is_depfile = parts[3] == "1";
            let src = edir.join("art").join(idx.to_string());
            let Ok(meta) = fs::metadata(&src) else {
                ok = false;
                break;
            };
            if !meta.is_file() || meta.len() != expected_size {
                ok = false;
                break;
            }
            if strict_verify {
                if let Ok((got_hash, _)) = hash::hash_file_hex(&src) {
                    if got_hash != expected_hash {
                        ok = false;
                        break;
                    }
                } else {
                    ok = false;
                    break;
                }
            }
            let dst = PathBuf::from(denorm_path(norm_key, target_root, out_dir));
            if is_depfile {
                if let Ok(raw) = fs::read_to_string(&src) {
                    let rewritten = cas::rewrite_depfile_paths(&raw, target_root, out_dir);
                    if let Some(parent) = dst.parent() {
                        let _ = fs::create_dir_all(parent);
                    }
                    if fs::write(&dst, rewritten).is_err() {
                        ok = false;
                        break;
                    }
                } else {
                    ok = false;
                    break;
                }
            } else if cas::hard_link_or_copy(&src, &dst).is_err() {
                ok = false;
                break;
            }
        }
        if !ok {
            continue;
        }

        let restored_rlink = out_dir.join(&rlink_name);
        if !restored_rlink.is_file() {
            continue;
        }
        let stdout = fs::read(edir.join("stdout.bin")).unwrap_or_default();
        let stderr = fs::read(edir.join("stderr.bin")).unwrap_or_default();
        let stdout = match std::str::from_utf8(&stdout) {
            Ok(s) => cas::rewrite_text_paths(s, target_root, out_dir).into_bytes(),
            Err(_) => stdout,
        };
        let stderr = match std::str::from_utf8(&stderr) {
            Ok(s) => cas::rewrite_text_paths(s, target_root, out_dir).into_bytes(),
            Err(_) => stderr,
        };
        return Some((edir, restored_rlink, stdout, stderr));
    }

    None
}

struct StoreRlinkRequest<'a> {
    cas_dir: &'a Path,
    compile_key: &'a str,
    dep_sig: &'a str,
    rlink_name: &'a str,
    norm_deps: &'a [String],
    env_deps: &'a [(String, Option<String>)],
    artifacts: &'a [ArtifactSpec],
    stdout: &'a [u8],
    stderr: &'a [u8],
    target_root: &'a Path,
    out_dir: &'a Path,
}

fn store_rlink_entry(req: &StoreRlinkRequest<'_>) -> io::Result<()> {
    let kdir = rlink_key_dir(req.cas_dir, req.compile_key);
    let final_dir = kdir.join(req.dep_sig);
    if final_dir.is_dir() && final_dir.join("manifest.tsv").is_file() {
        return Ok(());
    }
    fs::create_dir_all(&kdir)?;
    let stage_dir = kdir.join(format!(
        ".tmp-{}-{}",
        std::process::id(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let art_dir = stage_dir.join("art");
    fs::create_dir_all(&art_dir)?;

    let mut manifest = String::new();
    for (idx, a) in req.artifacts.iter().enumerate() {
        if !a.path.is_file() {
            let _ = fs::remove_dir_all(&stage_dir);
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("missing rlink artifact: {}", a.path.display()),
            ));
        }
        let dst = art_dir.join(idx.to_string());
        let (digest, size) = if a.is_depfile {
            if let Ok(raw) = fs::read_to_string(&a.path) {
                let normalized = cas::normalize_text_paths(&raw, req.target_root, req.out_dir);
                let bytes = normalized.as_bytes();
                let mut h = Hasher::new();
                h.update(bytes);
                let digest = h.finalize_hex();
                let size = bytes.len() as u64;
                fs::write(&dst, bytes)?;
                (digest, size)
            } else {
                let (digest, size) = hash::hash_file_hex(&a.path)?;
                cas::hard_link_or_copy(&a.path, &dst)?;
                (digest, size)
            }
        } else {
            let (digest, size) = hash::hash_file_hex(&a.path)?;
            cas::hard_link_or_copy(&a.path, &dst)?;
            (digest, size)
        };
        manifest.push_str(&format!(
            "{}\t{}\t{}\t{}\n",
            a.norm_key,
            digest,
            size,
            if a.is_depfile { "1" } else { "0" }
        ));
    }

    let norm_stdout = match std::str::from_utf8(req.stdout) {
        Ok(s) => cas::normalize_text_paths(s, req.target_root, req.out_dir).into_bytes(),
        Err(_) => req.stdout.to_vec(),
    };
    let norm_stderr = match std::str::from_utf8(req.stderr) {
        Ok(s) => cas::normalize_text_paths(s, req.target_root, req.out_dir).into_bytes(),
        Err(_) => req.stderr.to_vec(),
    };

    fs::write(
        stage_dir.join("rlink_name.txt"),
        format!("{}\n", req.rlink_name),
    )?;
    fs::write(stage_dir.join("deps.txt"), req.norm_deps.join("\n"))?;
    if !req.env_deps.is_empty() {
        let norm_env: Vec<(String, Option<String>)> = req
            .env_deps
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    v.as_deref()
                        .map(|s| cas::normalize_text_paths(s, req.target_root, req.out_dir)),
                )
            })
            .collect();
        fs::write(
            stage_dir.join("env_deps.txt"),
            depfile::encode_env_deps(&norm_env),
        )?;
    }
    fs::write(stage_dir.join("manifest.tsv"), manifest)?;
    fs::write(stage_dir.join("stdout.bin"), norm_stdout)?;
    fs::write(stage_dir.join("stderr.bin"), norm_stderr)?;
    fs::write(
        stage_dir.join(".last_used"),
        format!("{}\n", now_unix_secs()),
    )?;

    if final_dir.exists() {
        let _ = fs::remove_dir_all(&stage_dir);
        return Ok(());
    }
    if fs::rename(&stage_dir, &final_dir).is_err() {
        let _ = fs::remove_dir_all(&stage_dir);
    }
    ensure_cachedir_tag(req.cas_dir);
    Ok(())
}

fn snapshot_rcgu_objects(out_dir: &Path) -> BTreeSet<PathBuf> {
    let mut set = BTreeSet::new();
    let Ok(rd) = fs::read_dir(out_dir) else {
        return set;
    };
    for ent in rd.flatten() {
        let p = ent.path();
        if p.is_file()
            && p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".rcgu.o"))
        {
            set.insert(p);
        }
    }
    set
}

fn run_rustc_streaming(rustc: &str, args: &[String]) -> (i32, Vec<u8>, Vec<u8>) {
    let mut child = match Command::new(rustc)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("cargo-nitro: failed to spawn {rustc}: {e}");
            return (1, Vec::new(), Vec::new());
        }
    };

    let mut child_stdout = child.stdout.take();
    let mut child_stderr = child.stderr.take();
    let mut captured_stdout = Vec::new();
    let mut captured_stderr = Vec::new();

    std::thread::scope(|s| {
        let out_handle = s.spawn(|| {
            let mut buf = Vec::new();
            if let Some(mut pipe) = child_stdout.take() {
                let mut chunk = [0u8; 8192];
                let mut dst = io::stdout().lock();
                while let Ok(n) = pipe.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    let _ = dst.write_all(&chunk[..n]);
                    let _ = dst.flush();
                    buf.extend_from_slice(&chunk[..n]);
                }
            }
            buf
        });
        let err_handle = s.spawn(|| {
            let mut buf = Vec::new();
            if let Some(mut pipe) = child_stderr.take() {
                let mut chunk = [0u8; 8192];
                let mut dst = io::stderr().lock();
                while let Ok(n) = pipe.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    let _ = dst.write_all(&chunk[..n]);
                    let _ = dst.flush();
                    buf.extend_from_slice(&chunk[..n]);
                }
            }
            buf
        });
        captured_stdout = out_handle.join().unwrap_or_default();
        captured_stderr = err_handle.join().unwrap_or_default();
    });

    let code = child.wait().ok().and_then(|s| s.code()).unwrap_or(1);
    (code, captured_stdout, captured_stderr)
}

fn compute_crate_stem(args: &[String], crate_name: &str) -> String {
    let extra = args
        .iter()
        .find_map(|a| {
            a.strip_prefix("extra-filename=")
                .or_else(|| a.strip_prefix("-Cextra-filename="))
        })
        .unwrap_or("");
    format!("{crate_name}{extra}")
}

fn find_flag_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    let mut i = 0;
    while i < args.len() {
        if args[i] == flag {
            return args.get(i + 1).map(|s| s.as_str());
        }
        if let Some(rest) = args[i].strip_prefix(flag).and_then(|r| r.strip_prefix('=')) {
            return Some(rest);
        }
        i += 1;
    }
    None
}

fn denorm_path(p: &str, target_root: &Path, out_dir: &Path) -> String {
    let join = |base: &Path, rest: &str| {
        let base_s = base.to_string_lossy();
        let trimmed = base_s.trim_end_matches(['\\', '/']);
        if cfg!(windows) {
            format!("{trimmed}{}", rest.replace('/', "\\"))
        } else {
            format!("{trimmed}{rest}")
        }
    };
    if let Some(rest) = p.strip_prefix("<OUT>") {
        return join(out_dir, rest);
    }
    if let Some(rest) = p.strip_prefix("<TARGET>") {
        return join(target_root, rest);
    }
    p.to_string()
}

fn env_deps_match(
    env_deps: &[(String, Option<String>)],
    target_root: &Path,
    out_dir: &Path,
) -> bool {
    for (name, expected) in env_deps {
        let current = std::env::var_os(name)
            .map(|v| cas::normalize_text_paths(&v.to_string_lossy(), target_root, out_dir));
        if &current != expected {
            return false;
        }
    }
    true
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn read_last_used_secs(entry_dir: &Path) -> u64 {
    let marker = entry_dir.join(".last_used");
    if let Ok(s) = fs::read_to_string(&marker)
        && let Ok(ts) = s.trim().parse::<u64>()
    {
        return ts;
    }
    fs::metadata(entry_dir)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn touch_last_used(entry_dir: &Path) {
    let now = now_unix_secs();
    if now.saturating_sub(read_last_used_secs(entry_dir)) < LAST_USED_TOUCH_INTERVAL_SECS {
        return;
    }
    let _ = fs::write(entry_dir.join(".last_used"), format!("{now}\n"));
}

fn ensure_cachedir_tag(cas_dir: &Path) {
    let tag = cas_dir.join("CACHEDIR.TAG");
    if !tag.exists() {
        let _ = fs::write(tag, CACHEDIR_TAG_CONTENT);
    }
}

fn record_stat(kind: &str, crate_name: &str) {
    if let Ok(path) = std::env::var("CARGO_NITRO_STATS_FILE")
        && !path.trim().is_empty()
        && let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(path)
    {
        let _ = writeln!(f, "{kind} {crate_name}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| a.to_string()).collect()
    }

    #[test]
    fn eligible_default_bin() {
        let args = s(&[
            "--crate-name",
            "app",
            "--emit=dep-info,link",
            "--out-dir",
            "/tmp/out",
            "src/main.rs",
        ]);
        assert!(is_link_only_eligible(&args));
    }

    #[test]
    fn eligible_explicit_bin_and_lto_off() {
        let args = s(&[
            "--crate-name",
            "app",
            "--crate-type",
            "bin",
            "-C",
            "lto=off",
            "--emit",
            "link",
            "--out-dir=/tmp/out",
            "src/main.rs",
        ]);
        assert!(is_link_only_eligible(&args));
    }

    #[test]
    fn ineligible_non_bin_crate_types() {
        for ct in [
            "proc-macro",
            "cdylib",
            "dylib",
            "staticlib",
            "rlib",
            "lib",
            "bin,rlib",
        ] {
            let args = s(&[
                "--crate-name",
                "foo",
                "--crate-type",
                ct,
                "--emit=link",
                "--out-dir",
                "/tmp/out",
                "src/lib.rs",
            ]);
            assert!(
                !is_link_only_eligible(&args),
                "expected ineligible for {ct}"
            );
        }
    }

    #[test]
    fn ineligible_with_lto_or_existing_z_flags() {
        let base = &[
            "--crate-name",
            "app",
            "--emit=link",
            "--out-dir",
            "/tmp/out",
            "src/main.rs",
        ];
        for extra in [
            &["-C", "lto=thin"][..],
            &["-Clto=fat"][..],
            &["-C", "lto"][..],
            &["-C", "linker-plugin-lto"][..],
            &["-Z", "link-only"][..],
            &["-Zno-link"][..],
        ] {
            let mut args = s(base);
            args.extend(s(extra));
            assert!(
                !is_link_only_eligible(&args),
                "expected ineligible for {extra:?}"
            );
        }
    }

    #[test]
    fn ineligible_missing_required_fields() {
        assert!(!is_link_only_eligible(&s(&[
            "--crate-name",
            "app",
            "--emit=metadata",
            "--out-dir",
            "/tmp/out",
            "src/main.rs",
        ])));
        assert!(!is_link_only_eligible(&s(&[
            "--crate-name",
            "app",
            "--emit=link",
            "src/main.rs",
        ])));
        assert!(!is_link_only_eligible(&s(&[
            "--emit=link",
            "--out-dir",
            "/tmp/out",
            "src/main.rs",
        ])));
        assert!(!is_link_only_eligible(&s(&[
            "--crate-name",
            "app",
            "--emit=link",
            "--out-dir",
            "/tmp/out",
        ])));
    }

    #[test]
    fn build_link_only_args_filters_and_preserves() {
        let orig = s(&[
            "--crate-name",
            "app",
            "--edition=2024",
            "--crate-type",
            "bin",
            "--emit=dep-info,link",
            "-C",
            "incremental=/tmp/inc",
            "-Cincremental=/tmp/inc2",
            "-C",
            "opt-level=0",
            "-L",
            "dependency=/tmp/deps",
            "-Lnative=/tmp/native",
            "--extern",
            "foo=/tmp/deps/libfoo.rlib",
            "--out-dir",
            "/tmp/out",
            "--target",
            "x86_64-pc-windows-msvc",
            "--error-format=json",
            "--json=diagnostic-rendered-ansi",
            "--color",
            "always",
            "--cap-lints",
            "warn",
            "-Z",
            "no-link",
            "src/main.rs",
        ]);
        let rlink = Path::new("/tmp/out/app-123.rlink");
        let built = build_link_only_args(&orig, rlink);

        assert_eq!(&built[0..3], &["-Z", "link-only", "/tmp/out/app-123.rlink"]);
        assert!(built.contains(&"--crate-name".to_string()));
        assert!(built.contains(&"app".to_string()));
        assert!(built.contains(&"--edition=2024".to_string()));
        assert!(built.contains(&"--crate-type".to_string()));
        assert!(built.contains(&"bin".to_string()));
        assert!(built.contains(&"opt-level=0".to_string()));
        assert!(built.contains(&"-L".to_string()));
        assert!(built.contains(&"dependency=/tmp/deps".to_string()));
        assert!(built.contains(&"-Lnative=/tmp/native".to_string()));
        assert!(built.contains(&"--extern".to_string()));
        assert!(built.contains(&"foo=/tmp/deps/libfoo.rlib".to_string()));
        assert!(built.contains(&"--out-dir".to_string()));
        assert!(built.contains(&"/tmp/out".to_string()));
        assert!(built.contains(&"--target".to_string()));
        assert!(built.contains(&"--error-format=json".to_string()));
        assert!(built.contains(&"--json=diagnostic-rendered-ansi".to_string()));
        assert!(built.contains(&"--color".to_string()));
        assert!(built.contains(&"--cap-lints".to_string()));

        assert!(!built.contains(&"src/main.rs".to_string()));
        assert!(!built.iter().any(|a| a.starts_with("--emit")));
        assert!(!built.iter().any(|a| a.contains("incremental=")));
        assert!(!built.contains(&"no-link".to_string()));
        assert_eq!(built.iter().filter(|a| *a == "link-only").count(), 1);
    }
}
