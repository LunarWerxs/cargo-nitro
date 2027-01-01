//! `RUSTC_WRAPPER` implementation for Cargo Nitro.
//! Soundly caches ALL crate types (`rlib`, `proc-macro`, `bin`, `cdylib`, `dylib`, `staticlib`)
//! using full SHA-256 content hashes of args, env, `--extern` inputs, `OUT_DIR`, and `.d` depfiles.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::cas::{self, ArtifactSpec};
use crate::depfile;
use crate::hash::Hasher;
use crate::inputs::InputGuard;
use crate::link_only;

const MAX_RESPONSE_FILE_DEPTH: usize = 8;

/// Expand rustc `@response` files (one argument per line, trimmed, blank lines ignored) up to
/// `MAX_RESPONSE_FILE_DEPTH` levels so flag inspection, path normalization, `-C incremental=`
/// stripping, and `--extern .rlib -> .rmeta` pipelining work identically when Cargo spills long
/// Windows command lines into `@*.rsp`. Original args are still passed to rustc verbatim.
pub(crate) fn expand_response_files(args: &[String]) -> Cow<'_, [String]> {
    if !args
        .iter()
        .any(|a| a.starts_with('@') && Path::new(&a[1..]).is_file())
    {
        return Cow::Borrowed(args);
    }
    let mut out = Vec::with_capacity(args.len() * 2);
    expand_response_files_inner(args, 0, &mut out);
    Cow::Owned(out)
}

fn expand_response_files_inner(args: &[String], depth: usize, out: &mut Vec<String>) {
    for a in args {
        if depth < MAX_RESPONSE_FILE_DEPTH
            && let Some(path_str) = a.strip_prefix('@')
            && let Ok(content) = fs::read_to_string(path_str)
        {
            let nested: Vec<String> = content
                .lines()
                .map(|l| l.trim_end_matches('\r'))
                .filter(|l| !l.trim().is_empty())
                .map(|l| l.to_string())
                .collect();
            expand_response_files_inner(&nested, depth + 1, out);
            continue;
        }
        out.push(a.clone());
    }
}

pub fn run_wrapper(args: &[String]) -> i32 {
    if args.is_empty() {
        eprintln!("cargo-nitro --wrapper: missing rustc command");
        return 2;
    }
    let rustc = &args[0];
    let rustc_args = &args[1..];
    let mut guard = InputGuard::new();
    let expanded_args = expand_response_files(rustc_args);
    let inspected_args: &[String] = &expanded_args;

    if std::env::var("CARGO_NITRO_DISABLE").as_deref() == Ok("1")
        || should_passthrough(inspected_args)
    {
        return exec_passthrough(rustc, rustc_args);
    }

    // Optional chaining into nitro-driver or a custom rustc driver.
    let custom_driver = std::env::var("CARGO_NITRO_DRIVER")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let has_custom_driver = custom_driver.is_some();
    let effective_rustc = custom_driver.unwrap_or_else(|| rustc.clone());

    let out_dir_flag = find_flag_value(inspected_args, "--out-dir").map(PathBuf::from);
    let Some(out_dir) = out_dir_flag else {
        return exec_passthrough(&effective_rustc, rustc_args);
    };
    let target_root = infer_target_root(&out_dir);
    let cas_dir = cas::default_cas_dir(Some(&target_root));

    // Inject deterministic /Brepro only on Windows MSVC targets (including host proc-macros).
    let mut final_args: Vec<String> = rustc_args.to_vec();
    let mut key_args: Vec<String> = inspected_args.to_vec();
    if is_msvc_target(inspected_args) && !has_brepro(inspected_args) && wants_link(inspected_args) {
        final_args.push("-C".to_string());
        final_args.push("link-arg=/Brepro".to_string());
        key_args.push("-C".to_string());
        key_args.push("link-arg=/Brepro".to_string());
    }

    // Tiered --fast-release mode: hot crates get ThinLTO + lld cache; cold deps get native code (-Os, no LTO).
    if std::env::var("CARGO_NITRO_FAST_RELEASE").as_deref() == Ok("1") {
        let thinlto_dir = std::env::var("CARGO_NITRO_THINLTO_CACHE_DIR")
            .ok()
            .filter(|s| !s.trim().is_empty());
        let hot_list = std::env::var("CARGO_NITRO_HOT_CRATES").unwrap_or_default();
        let cold_opt = std::env::var("CARGO_NITRO_COLD_OPT").unwrap_or_else(|_| "s".to_string());
        let lto_o0 = std::env::var("CARGO_NITRO_LTO_O0").as_deref() == Ok("1");
        apply_fast_release_tiering(
            &mut final_args,
            &mut key_args,
            inspected_args,
            thinlto_dir.as_deref(),
            &hot_list,
            &cold_opt,
            lto_o0,
        );
    }

    let rustc_ver = match std::env::var("CARGO_NITRO_RUSTC_VER_HASH")
        .ok()
        .filter(|s| cas::is_sha256_hex(s))
    {
        Some(h) if !has_custom_driver => h,
        _ => match cas::rustc_version_digest(&effective_rustc, &cas_dir) {
            Ok(v) => v,
            Err(_) => return exec_passthrough(&effective_rustc, &final_args),
        },
    };

    let primary_key = match compute_primary_key_guarded(
        &rustc_ver,
        &key_args,
        &target_root,
        &out_dir,
        &mut guard,
    ) {
        Ok(k) => k,
        Err(_) => return exec_passthrough(&effective_rustc, &final_args),
    };

    let norm_fn = |p: &str| cas::norm_path(p, &target_root, &out_dir);
    let rewrite_paths = |raw: &str| cas::rewrite_text_paths(raw, &target_root, &out_dir);

    let is_stub_check_workspace = std::env::var("CARGO_NITRO_STUB_CHECK").as_deref() == Ok("1")
        && is_metadata_only(&key_args)
        && !is_dep_crate(&key_args);
    // Under early cutoff, attempt the cached `-Z no-link` / `-Z link-only` fast path for
    // binary targets before falling back to a full compile.
    if has_custom_driver
        && std::env::var("CARGO_NITRO_EARLY_CUTOFF").as_deref() == Ok("1")
        && std::env::var("CARGO_NITRO_LINK_ONLY").as_deref() != Ok("0")
        && link_only::is_link_only_eligible(&key_args)
        && !is_stub_check_workspace
        && let Some(code) = link_only::try_link_only_build(&link_only::LinkOnlyRequest {
            effective_rustc: &effective_rustc,
            rustc_ver: &rustc_ver,
            final_args: &final_args,
            key_args: &key_args,
            cas_dir: &cas_dir,
            target_root: &target_root,
            out_dir: &out_dir,
        })
    {
        return code;
    }
    // Under early cutoff, an intermediate `rlib` can be a CAS HIT even when a transitive
    // dependency's `.rlib` body changed. Linking crates (`bin`, `test`, `cdylib`) only receive
    // direct `--extern` args from Cargo, so always relink them under early cutoff to prevent
    // shipping a stale transitive function body.
    let skip_cas_lookup = is_stub_check_workspace
        || (wants_link(&key_args)
            && std::env::var("CARGO_NITRO_EARLY_CUTOFF").as_deref() == Ok("1"));

    // Fast path: check CAS for an entry whose entire recorded `.d` input graph matches byte-for-byte.
    if !skip_cas_lookup
        && let Some((stdout, stderr)) = cas::find_and_restore(
            &cas_dir,
            &primary_key,
            &target_root,
            &out_dir,
            norm_fn,
            |raw| rewrite_paths(raw),
        )
    {
        let _ = io::stdout().write_all(&stdout);
        let _ = io::stderr().write_all(&stderr);
        if std::env::var("CARGO_NITRO_LOG").as_deref() == Ok("1") {
            let krate = find_flag_value(&key_args, "--crate-name").unwrap_or("?");
            eprintln!("[cargo-nitro] HIT  {krate}");
        }
        record_stat("HIT", &key_args);
        return 0;
    }

    // Cache miss: execute rustc while streaming stdout/stderr in real time (so Cargo's
    // `--json=artifacts` `.rmeta` pipelining notifications are never stalled) and teeing bytes
    // into buffers for `cas::store_entry`.
    let mut cmd = Command::new(&effective_rustc);
    cmd.args(&final_args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Metadata-only checks (e.g. `cargo nitro check`) perform no codegen; skip recursive
    // `global_asm!`/`naked_asm!` filesystem scans inside `nitro-driver`.
    if has_custom_driver && is_metadata_only(&key_args) {
        cmd.env_remove("CARGO_NITRO_CRANELIFT");
        cmd.env_remove("CARGO_NITRO_FORCE_OPT0");
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("cargo-nitro: failed to spawn {effective_rustc}: {e}");
            return 1;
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

    let status = match child.wait() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("cargo-nitro: failed waiting for {effective_rustc}: {e}");
            return 1;
        }
    };

    let code = status.code().unwrap_or(1);
    if code != 0 {
        return code;
    }
    record_stat("MISS", &key_args);

    // Never store stubbed `check` metadata in the shared CAS.
    if is_stub_check_workspace {
        return 0;
    }

    if let Some(collected) = collect_outputs_and_deps(&key_args, &target_root, &out_dir)
        && let Some(dep_sig) = cas::hash_dep_list(&collected.deps, norm_fn)
    {
        // `@response` files belong to Cargo; rustc read them on its own after we did.
        let proof = if expand_response_files(rustc_args) == expanded_args {
            guard.verify(&collected.deps)
        } else {
            Err("a response file changed".to_string())
        };
        if let Err(why) = proof {
            report_not_stored(find_flag_value(&key_args, "--crate-name"), &why);
        } else {
            let norm_deps: Vec<String> = collected.deps.iter().map(|p| norm_fn(p)).collect();
            let _ = cas::store_entry(&cas::StoreRequest {
                cas_dir: &cas_dir,
                primary_key: &primary_key,
                dep_sig: &dep_sig,
                norm_deps: &norm_deps,
                env_deps: &collected.env_deps,
                artifacts: &collected.artifacts,
                stdout: &captured_stdout,
                stderr: &captured_stderr,
                target_root: &target_root,
                out_dir: &out_dir,
            });
        }
        if std::env::var("CARGO_NITRO_LOG").as_deref() == Ok("1") {
            let krate = find_flag_value(&key_args, "--crate-name").unwrap_or("?");
            eprintln!(
                "[cargo-nitro] MISS {krate} ({} deps, {} outputs)",
                collected.deps.len(),
                collected.artifacts.len()
            );
        }
    }

    0
}

fn should_passthrough(args: &[String]) -> bool {
    if args.is_empty() {
        return true;
    }
    for a in args {
        if a == "-vV"
            || a == "-V"
            || a == "--version"
            || a == "--print"
            || a.starts_with("--print=")
            || a == "-"
        {
            return true;
        }
    }
    // Skip build-script executions' `--crate-name ___` probes.
    if find_flag_value(args, "--crate-name") == Some("___") {
        return true;
    }
    // Require explicit --out-dir and --emit containing something cacheable.
    find_flag_value(args, "--out-dir").is_none()
}

fn has_brepro(args: &[String]) -> bool {
    args.iter()
        .any(|a| a.to_ascii_lowercase().contains("/brepro"))
}

pub(crate) fn is_metadata_only(args: &[String]) -> bool {
    let mut saw_emit = false;
    let mut has_metadata = false;
    let mut has_codegen = false;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let val = if let Some(v) = a.strip_prefix("--emit=") {
            Some(v)
        } else if a == "--emit" {
            i += 1;
            args.get(i).map(|s| s.as_str())
        } else {
            None
        };
        if let Some(v) = val {
            saw_emit = true;
            for part in v.split(',') {
                match part {
                    "metadata" => has_metadata = true,
                    "link" | "obj" | "llvm-bc" | "llvm-ir" | "asm" | "mir" => has_codegen = true,
                    _ => {}
                }
            }
        }
        i += 1;
    }
    saw_emit && has_metadata && !has_codegen
}

fn wants_link(args: &[String]) -> bool {
    let mut has_emit_link = false;
    let mut crate_types: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if let Some(v) = a.strip_prefix("--emit=") {
            if v.split(',').any(|p| p == "link") {
                has_emit_link = true;
            }
        } else if a == "--emit"
            && let Some(v) = args.get(i + 1)
        {
            if v.split(',').any(|p| p == "link") {
                has_emit_link = true;
            }
            i += 2;
            continue;
        } else if let Some(v) = a.strip_prefix("--crate-type=") {
            crate_types.extend(v.split(','));
        } else if a == "--crate-type"
            && let Some(v) = args.get(i + 1)
        {
            crate_types.extend(v.split(','));
            i += 2;
            continue;
        }
        i += 1;
    }
    if !has_emit_link {
        return false;
    }
    // Missing `--crate-type` defaults to `bin`, which links.
    if crate_types.is_empty() {
        return true;
    }
    crate_types.iter().any(|ct| !matches!(*ct, "rlib" | "lib"))
}

fn exec_passthrough(rustc: &str, args: &[String]) -> i32 {
    match Command::new(rustc).args(args).status() {
        Ok(s) => s.code().unwrap_or(1),
        Err(e) => {
            eprintln!("cargo-nitro: failed to run {rustc}: {e}");
            1
        }
    }
}

pub(crate) fn infer_target_root(out_dir: &Path) -> PathBuf {
    // Support both classic Cargo layout:
    //   `<target>/<profile>/deps`
    //   `<target>/<triple>/<profile>/deps`
    //   `<target>/<profile>/build/<pkg>-<hash>`
    // and Cargo 1.100+ layout:
    //   `<target>/<profile>/build/<pkg>/<hash>/out`
    //   `<target>/<triple>/<profile>/build/<pkg>/<hash>/out`
    let mut cur = out_dir;
    while let Some(name) = cur.file_name().and_then(|s| s.to_str()) {
        if (name == "build" || name == "deps")
            && let Some(profile_dir) = cur.parent()
        {
            return strip_profile_and_triple(profile_dir);
        }
        if matches!(name, "debug" | "release") && cur.parent().is_some() {
            return strip_profile_and_triple(cur);
        }
        match cur.parent() {
            Some(p) => cur = p,
            None => break,
        }
    }
    out_dir.to_path_buf()
}

fn looks_like_target_triple(name: &str) -> bool {
    const ARCH_PREFIXES: &[&str] = &[
        "x86_64-",
        "aarch64-",
        "i686-",
        "i586-",
        "arm-",
        "armv7-",
        "thumbv",
        "wasm32-",
        "wasm64-",
        "riscv32",
        "riscv64",
        "powerpc",
        "s390x-",
        "loongarch64-",
        "mips",
        "sparc",
        "nvptx",
        "bpf",
    ];
    ARCH_PREFIXES.iter().any(|p| name.starts_with(p)) && name.contains('-')
}

fn strip_profile_and_triple(profile_dir: &Path) -> PathBuf {
    // `<target>/<profile>` -> `<target>`
    let Some(parent) = profile_dir.parent() else {
        return profile_dir.to_path_buf();
    };
    // If `<parent>` looks like a target triple (e.g. `x86_64-pc-windows-msvc`), step up one more
    // level to `<target>`, provided `<parent>` has a grandparent.
    if let Some(pname) = parent.file_name().and_then(|s| s.to_str())
        && looks_like_target_triple(pname)
        && let Some(target) = parent.parent()
    {
        return target.to_path_buf();
    }
    parent.to_path_buf()
}

fn record_stat(kind: &str, args: &[String]) {
    if let Ok(path) = std::env::var("CARGO_NITRO_STATS_FILE")
        && !path.trim().is_empty()
    {
        let krate = find_flag_value(args, "--crate-name").unwrap_or("?");
        if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(f, "{kind} {krate}");
        }
    }
}

fn norm_arg(a: &str, target_root: &Path, out_dir: &Path) -> String {
    if let Some((prefix, val)) = a.split_once('=') {
        format!("{prefix}={}", cas::norm_path(val, target_root, out_dir))
    } else {
        cas::norm_path(a, target_root, out_dir)
    }
}

/// Say why a finished compile was not cached (only with `CARGO_NITRO_LOG=1`).
pub(crate) fn report_not_stored(what: Option<&str>, why: &str) {
    if std::env::var("CARGO_NITRO_LOG").as_deref() == Ok("1") {
        let what = what.unwrap_or("?");
        eprintln!("[cargo-nitro] NOT STORED {what}: {why} during the compile");
    }
}

#[cfg(test)]
pub(crate) fn compute_primary_key(
    rustc_ver: &str,
    args: &[String],
    target_root: &Path,
    out_dir: &Path,
) -> io::Result<String> {
    compute_primary_key_guarded(
        rustc_ver,
        args,
        target_root,
        out_dir,
        &mut InputGuard::new(),
    )
}

fn compute_primary_key_guarded(
    rustc_ver: &str,
    args: &[String],
    target_root: &Path,
    out_dir: &Path,
    guard: &mut InputGuard,
) -> io::Result<String> {
    let mut h = Hasher::new();
    h.update_str("cargo-nitro-v3");
    h.update_str(rustc_ver);

    let expanded = expand_response_files(args);
    let args: &[String] = &expanded;
    let is_linking = wants_link(args);

    // Hash normalized arguments + FULL contents of every `--extern` file (with `@response` expanded).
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
        if a == "--extern"
            && let Some(val) = args.get(i + 1)
        {
            h.update_str("--extern");
            if let Some((name, path_str)) = val.split_once('=') {
                h.update_str(name);
                let p = Path::new(path_str);
                // When early cutoff is enabled and we are not linking, prefer the interface-only
                // `.nitro-svh` sidecar emitted by `nitro-driver` so body-only edits hit CAS downstream.
                let use_early_cutoff =
                    !is_linking && std::env::var("CARGO_NITRO_EARLY_CUTOFF").as_deref() == Ok("1");
                // Cargo pipelining passes `.rmeta` during cold builds and `.rlib` during warm
                // builds (once both are restored). Non-linking rlib/lib crates only read `.rmeta`,
                // so normalize to the sibling `.rmeta` when available to avoid pipelining misses.
                let hash_path = if use_early_cutoff && p.with_extension("nitro-svh").is_file() {
                    p.with_extension("nitro-svh")
                } else if !is_linking
                    && p.extension().is_some_and(|e| e == "rlib")
                    && p.with_extension("rmeta").is_file()
                {
                    p.with_extension("rmeta")
                } else {
                    p.to_path_buf()
                };
                if hash_path.is_file() {
                    guard.hash_known(&mut h, &hash_path)?;
                } else {
                    h.update_str(&cas::norm_path(path_str, target_root, out_dir));
                }
            } else {
                h.update_str(val);
            }
            i += 2;
            continue;
        }
        h.update_str(&norm_arg(a, target_root, out_dir));
        i += 1;
    }

    // Hash all relevant environment variables deterministically (case-normalized on Windows).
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
            hash_dir_recursive(p, p, &mut h, guard)?;
        }
    }

    Ok(h.finalize_hex())
}

pub(crate) fn hash_dir_recursive(
    root: &Path,
    dir: &Path,
    h: &mut Hasher,
    guard: &mut InputGuard,
) -> io::Result<()> {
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
            hash_dir_recursive(root, &p, h, guard)?;
        } else if p.is_file() {
            h.update_str(&rel);
            guard.hash_known(h, &p)?;
        }
    }
    Ok(())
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

struct CollectedOutputs {
    deps: Vec<String>,
    env_deps: Vec<(String, Option<String>)>,
    artifacts: Vec<ArtifactSpec>,
}

fn collect_outputs_and_deps(
    args: &[String],
    target_root: &Path,
    out_dir: &Path,
) -> Option<CollectedOutputs> {
    let crate_name = find_flag_value(args, "--crate-name")?;
    let extra = args
        .iter()
        .find_map(|a| {
            a.strip_prefix("extra-filename=")
                .or_else(|| a.strip_prefix("-Cextra-filename="))
        })
        .unwrap_or("");
    let stem = format!("{crate_name}{extra}");

    let mut artifacts = Vec::new();
    let mut depfile_path: Option<PathBuf> = None;

    // Collect every file inside out_dir matching this crate's stem (or lib<stem>).
    let lib_stem = format!("lib{stem}");
    if let Ok(rd) = fs::read_dir(out_dir) {
        for ent in rd.flatten() {
            let p = ent.path();
            if !p.is_file() {
                continue;
            }
            let fname = ent.file_name().to_string_lossy().to_string();
            let base = fname.split('.').next().unwrap_or("");
            if base == stem || base == lib_stem {
                let is_d = fname.ends_with(".d");
                if is_d {
                    depfile_path = Some(p.clone());
                }
                let norm_key = cas::norm_path(&p.to_string_lossy(), target_root, out_dir);
                artifacts.push(ArtifactSpec {
                    path: p,
                    norm_key,
                    is_depfile: is_d,
                });
            }
        }
    }

    if artifacts.is_empty() {
        return None;
    }

    let mut deps = Vec::new();
    let mut env_deps = Vec::new();
    if let Some(dp) = depfile_path
        && let Ok(content) = fs::read_to_string(&dp)
    {
        deps = depfile::existing_dep_files(&dp, &content)?;
        env_deps = depfile::parse_env_deps(&content);
    }

    // Always include the crate root source file even if `.d` wasn't emitted.
    // Resolve relative paths against `current_dir()` so they match `existing_dep_files`
    // and avoid hashing the crate root twice.
    if let Some(src) = args
        .iter()
        .find(|a| a.ends_with(".rs") && Path::new(a.as_str()).is_file())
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

    // If we have zero input files tracked, refuse to cache (fail safe).
    if deps.is_empty() {
        return None;
    }

    Some(CollectedOutputs {
        deps,
        env_deps,
        artifacts,
    })
}

fn is_dep_crate(args: &[String]) -> bool {
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--cap-lints" && args.get(i + 1).is_some_and(|v| v == "allow") {
            return true;
        }
        if args[i] == "--cap-lints=allow" {
            return true;
        }
        i += 1;
    }
    false
}

fn is_proc_macro(args: &[String]) -> bool {
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--crate-type" && args.get(i + 1).is_some_and(|v| v == "proc-macro") {
            return true;
        }
        if let Some(v) = args[i].strip_prefix("--crate-type=")
            && v.split(',').any(|t| t == "proc-macro")
        {
            return true;
        }
        i += 1;
    }
    false
}

fn is_build_script(args: &[String]) -> bool {
    matches!(
        find_flag_value(args, "--crate-name"),
        Some("build_script_build" | "build_script_main")
    )
}

fn strip_c_flag(args: &mut Vec<String>, prefix: &str) {
    let mut i = 0;
    while i < args.len() {
        if args[i] == "-C" && args.get(i + 1).is_some_and(|v| v.starts_with(prefix)) {
            args.remove(i);
            args.remove(i);
            continue;
        }
        if let Some(rest) = args[i].strip_prefix("-C")
            && rest.starts_with(prefix)
        {
            args.remove(i);
            continue;
        }
        i += 1;
    }
}

fn rewrite_c_flag(args: &mut Vec<String>, prefix: &str, new_val: &str, append_if_missing: bool) {
    let mut found = false;
    let mut i = 0;
    while i < args.len() {
        if args[i] == "-C" && args.get(i + 1).is_some_and(|v| v.starts_with(prefix)) {
            args[i + 1] = new_val.to_string();
            found = true;
            i += 2;
            continue;
        }
        if let Some(rest) = args[i].strip_prefix("-C")
            && rest.starts_with(prefix)
        {
            args[i] = format!("-C{new_val}");
            found = true;
        }
        i += 1;
    }
    if !found && append_if_missing {
        args.push("-C".to_string());
        args.push(new_val.to_string());
    }
}

fn is_valid_opt_level(v: &str) -> bool {
    matches!(v, "0" | "1" | "2" | "3" | "s" | "z")
}

/// Apply Databend/Rattle-inspired tiered `--fast-release` optimization flags.
/// - Cold third-party dependencies: `-C opt-level=<cold_opt>` (default `s`), `embed-bitcode=no`, no LTO.
/// - Hot crates (workspace + `CARGO_NITRO_HOT_CRATES`): keep `opt-level=3`, use `linker-plugin-lto`
///   with `lld`'s ThinLTO cache when `thinlto_dir` is provided (else `-C lto=thin`).
/// - Cache dir paths are intentionally omitted from `key_args` so moving CAS doesn't cause misses.
pub(crate) fn apply_fast_release_tiering(
    final_args: &mut Vec<String>,
    key_args: &mut Vec<String>,
    inspected_args: &[String],
    thinlto_dir: Option<&str>,
    hot_crates_csv: &str,
    cold_opt_raw: &str,
    lto_o0: bool,
) {
    if is_metadata_only(inspected_args)
        || is_proc_macro(inspected_args)
        || is_build_script(inspected_args)
    {
        return;
    }
    let crate_name = find_flag_value(inspected_args, "--crate-name").unwrap_or("");
    let in_hot_list = hot_crates_csv
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .any(|c| c == crate_name);
    let is_hot = !is_dep_crate(inspected_args) || in_hot_list;

    if !is_hot {
        let cold_opt = if is_valid_opt_level(cold_opt_raw.trim()) {
            cold_opt_raw.trim()
        } else {
            "s"
        };
        let opt_val = format!("opt-level={cold_opt}");
        for target in [&mut *final_args, &mut *key_args] {
            rewrite_c_flag(target, "opt-level=", &opt_val, true);
            rewrite_c_flag(target, "codegen-units=", "codegen-units=16", false);
            strip_c_flag(target, "lto=");
            strip_c_flag(target, "lto");
            strip_c_flag(target, "linker-plugin-lto");
            rewrite_c_flag(target, "embed-bitcode=", "embed-bitcode=no", true);
        }
        return;
    }

    let linking = wants_link(inspected_args);
    let msvc = is_msvc_target(inspected_args);
    if let Some(cache_dir) = thinlto_dir {
        for target in [&mut *final_args, &mut *key_args] {
            strip_c_flag(target, "lto=");
            strip_c_flag(target, "lto");
            rewrite_c_flag(target, "linker-plugin-lto", "linker-plugin-lto", true);
            if !linking {
                rewrite_c_flag(target, "embed-bitcode=", "embed-bitcode=yes", true);
            }
        }
        if linking {
            if msvc {
                final_args.push("-C".to_string());
                final_args.push(format!("link-arg=/lldltocache:{cache_dir}"));
                final_args.push("-C".to_string());
                final_args
                    .push("link-arg=/lldltocachepolicy:cache_size_bytes=2147483648".to_string());
                if lto_o0 {
                    final_args.push("-C".to_string());
                    final_args.push("link-arg=/opt:lldlto=0".to_string());
                    key_args.push("-C".to_string());
                    key_args.push("link-arg=/opt:lldlto=0".to_string());
                }
            } else {
                final_args.push("-C".to_string());
                final_args.push(format!("link-arg=-Wl,--thinlto-cache-dir={cache_dir}"));
                final_args.push("-C".to_string());
                final_args.push(
                    "link-arg=-Wl,--thinlto-cache-policy=cache_size_bytes=2147483648".to_string(),
                );
                if lto_o0 {
                    final_args.push("-C".to_string());
                    final_args.push("link-arg=-Wl,--lto-O0".to_string());
                    key_args.push("-C".to_string());
                    key_args.push("link-arg=-Wl,--lto-O0".to_string());
                }
            }
        }
    } else if linking {
        for target in [&mut *final_args, &mut *key_args] {
            rewrite_c_flag(target, "lto=", "lto=thin", true);
        }
    }
}

fn is_msvc_target(args: &[String]) -> bool {
    if let Some(target) = find_flag_value(args, "--target") {
        target.ends_with("-windows-msvc")
    } else {
        cfg!(all(windows, target_env = "msvc"))
    }
}

#[cfg(test)]
mod tests {
    use super::is_msvc_target;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|x| (*x).to_string()).collect()
    }

    #[test]
    fn brepro_only_targets_windows_msvc() {
        assert!(!is_msvc_target(&s(&["--target", "wasm32-unknown-unknown"])));
        assert!(!is_msvc_target(&s(&["--target=wasm32-unknown-unknown"])));
        assert!(!is_msvc_target(&s(&[
            "--target",
            "x86_64-unknown-linux-gnu"
        ])));
        assert!(is_msvc_target(&s(&["--target", "x86_64-pc-windows-msvc"])));
        assert!(is_msvc_target(&s(&["--target", "aarch64-pc-windows-msvc"])));
        assert_eq!(is_msvc_target(&[]), cfg!(all(windows, target_env = "msvc")));
    }
}
