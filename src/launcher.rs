//! High-level Cargo launcher (`cargo nitro build|test|check|run|clippy|status|cache-prune|cache-clear`).
//! Pure CPU, zero external dependencies. Works zero-config on stable Rust as a SHA-256 build cache,
//! and automatically unlocks 3x-5x faster cold dev builds when `nitro-driver` + nightly are installed.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::cas;

const PINNED_NIGHTLY: &str = "nightly-2026-12-21";

pub fn run_launcher(subcmd: &str, args: &[String]) -> i32 {
    match subcmd {
        "status" => {
            let dir = cas::default_cas_dir(None);
            let st = cas::stats(&dir);
            let cap = cas::max_cache_bytes();
            let cap_label = if cap == 0 {
                "unlimited".to_string()
            } else {
                format!("{:.2} GiB", cap as f64 / (1024.0 * 1024.0 * 1024.0))
            };
            let driver_status = match resolve_driver_path(None) {
                Some(p) => format!("{} (ready)", p.display()),
                None => "not installed — optional for 3x-5x cold dev builds".to_string(),
            };
            let nightly_status = match resolve_nightly_toolchain() {
                Some(tc) => tc,
                None => "not installed (caching runs on stable Rust)".to_string(),
            };
            println!(
                "cargo-nitro CAS: {}\n  primary keys:      {}\n  stored entries:    {}\n  stored bytes:      {:.2} MiB\n  rlink entries:     {} ({:.2} MiB)\n  cc entries:        {} ({:.2} MiB)\n  thinlto cache:     {:.2} MiB\n  max cap:           {}\n  nitro-driver:   {}\n  nightly toolchain: {}",
                dir.display(),
                st.primary_buckets,
                st.total_entries,
                st.total_bytes as f64 / (1024.0 * 1024.0),
                st.rlink_entries,
                st.rlink_bytes as f64 / (1024.0 * 1024.0),
                st.cc_entries,
                st.cc_bytes as f64 / (1024.0 * 1024.0),
                st.thinlto_bytes as f64 / (1024.0 * 1024.0),
                cap_label,
                driver_status,
                nightly_status,
            );
            0
        }
        "cache-prune" => {
            let dry_run = args.iter().any(|a| a == "--dry-run");
            let dir = cas::default_cas_dir(None);
            let cap = cas::max_cache_bytes();
            let max_age = cas::max_cache_age_secs();
            let cap_label = if cap == 0 {
                "unlimited".to_string()
            } else {
                format!("{:.2} GiB", cap as f64 / (1024.0 * 1024.0 * 1024.0))
            };
            if dry_run {
                match cas::plan_prune(&dir, cap, max_age) {
                    Ok(plan) => {
                        println!(
                            "cargo-nitro (dry-run): would prune {} entries ({:.2} MiB freed), remaining {:.2} MiB / {}",
                            plan.to_remove.len(),
                            plan.freed_bytes as f64 / (1024.0 * 1024.0),
                            plan.total_bytes.saturating_sub(plan.freed_bytes) as f64
                                / (1024.0 * 1024.0),
                            cap_label,
                        );
                        0
                    }
                    Err(e) => {
                        eprintln!("cargo-nitro: prune plan failed: {e}");
                        1
                    }
                }
            } else {
                match cas::prune_with_policy(&dir, cap, max_age) {
                    Ok((removed, freed)) => {
                        let st = cas::stats(&dir);
                        println!(
                            "cargo-nitro: pruned {} entries ({:.2} MiB freed), remaining {:.2} MiB / {}",
                            removed,
                            freed as f64 / (1024.0 * 1024.0),
                            st.total_bytes as f64 / (1024.0 * 1024.0),
                            cap_label,
                        );
                        0
                    }
                    Err(e) => {
                        eprintln!("cargo-nitro: prune failed: {e}");
                        1
                    }
                }
            }
        }
        "cache-clear" => {
            let dir = cas::default_cas_dir(None);
            match cas::clear(&dir) {
                Ok(()) => {
                    println!("cargo-nitro: cleared {}", dir.display());
                    0
                }
                Err(e) => {
                    eprintln!("cargo-nitro: clear failed: {e}");
                    1
                }
            }
        }
        "build" | "test" | "check" | "run" | "clippy" => run_cargo(subcmd, args),
        other => {
            eprintln!(
                "cargo-nitro: unknown subcommand '{other}' (expected build|test|check|run|clippy|status|doctor|cache-prune|cache-clear)"
            );
            2
        }
    }
}

fn driver_bin_name() -> &'static str {
    if cfg!(windows) {
        "nitro-driver.exe"
    } else {
        "nitro-driver"
    }
}

/// Locate `nitro-driver`:
/// 1. Explicit `--driver` flag if provided and exists.
/// 2. `CARGO_NITRO_DRIVER` env var if non-empty and exists.
/// 3. Sibling binary next to `cargo-nitro`.
/// 4. `PATH` lookup.
pub(crate) fn resolve_driver_path(explicit: Option<&str>) -> Option<PathBuf> {
    if let Some(d) = explicit {
        let p = PathBuf::from(d);
        if p.is_file() {
            return Some(p);
        }
        return None;
    }
    if let Ok(env_d) = std::env::var("CARGO_NITRO_DRIVER")
        && !env_d.trim().is_empty()
    {
        let p = PathBuf::from(env_d);
        if p.is_file() {
            return Some(p);
        }
    }
    let name = driver_bin_name();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join(name);
        if sibling.is_file() {
            return Some(sibling);
        }
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Resolve the nightly toolchain to use with `nitro-driver` / Cranelift:
/// 1. `CARGO_NITRO_TOOLCHAIN` env var if installed.
/// 2. `nightly-2026-12-21` if installed.
/// 3. `nightly` if installed.
pub(crate) fn resolve_nightly_toolchain() -> Option<String> {
    if let Ok(tc) = std::env::var("CARGO_NITRO_TOOLCHAIN")
        && !tc.trim().is_empty()
        && has_toolchain(tc.trim())
    {
        return Some(tc.trim().to_string());
    }
    if has_toolchain(PINNED_NIGHTLY) {
        return Some(PINNED_NIGHTLY.to_string());
    }
    if has_toolchain("nightly") {
        return Some("nightly".to_string());
    }
    None
}

fn nightly_sysroot(toolchain: &str) -> Option<PathBuf> {
    let out = Command::new("rustc")
        .arg(format!("+{toolchain}"))
        .arg("--print")
        .arg("sysroot")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let root = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let path = PathBuf::from(root);
    path.is_dir().then_some(path)
}

fn has_toolchain(name: &str) -> bool {
    let Ok(out) = Command::new("rustup").args(["toolchain", "list"]).output() else {
        return false;
    };
    let s = String::from_utf8_lossy(&out.stdout);
    s.lines().any(|l| l.starts_with(name))
}

/// Resolve the real full `rustc` executable path via `RUSTC` env (when no explicit toolchain is
/// requested), `rustup which`, or `PATH` lookup so `cas::rustc_version_digest` can stat the binary
/// and populate the disk cache on both Windows and Linux.
pub(crate) fn resolve_rustc_path(toolchain: Option<&str>) -> Option<PathBuf> {
    if toolchain.is_none()
        && let Some(env_rustc) = std::env::var_os("RUSTC")
        && !env_rustc.is_empty()
    {
        let p = PathBuf::from(env_rustc);
        let self_exe = std::env::current_exe().ok();
        if p.is_file() && self_exe.as_deref() != Some(p.as_path()) {
            return Some(p);
        }
    }

    let mut cmd = Command::new("rustup");
    cmd.arg("which");
    if let Some(tc) = toolchain {
        cmd.arg("--toolchain").arg(tc);
    }
    cmd.arg("rustc");
    if let Ok(out) = cmd.output()
        && out.status.success()
    {
        let p = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
        if p.is_file() {
            return Some(p);
        }
    }

    let bin_name = if cfg!(windows) { "rustc.exe" } else { "rustc" };
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let candidate = dir.join(bin_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

pub(crate) fn find_on_path(bin_name: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&paths) {
        let candidate = dir.join(bin_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn parse_cargo_jobs(cargo_args: &[String], cpus: usize) -> usize {
    let mut i = 0;
    while i < cargo_args.len() {
        let a = &cargo_args[i];
        if a == "-j" || a == "--jobs" {
            if let Some(v) = cargo_args.get(i + 1)
                && let Ok(n) = v.trim().parse::<usize>()
                && n > 0
            {
                return n;
            }
            i += 2;
            continue;
        }
        if let Some(v) = a.strip_prefix("-j").or_else(|| a.strip_prefix("--jobs="))
            && let Ok(n) = v.trim().parse::<usize>()
            && n > 0
        {
            return n;
        }
        i += 1;
    }
    if let Ok(raw) = std::env::var("CARGO_BUILD_JOBS")
        && let Ok(n) = raw.trim().parse::<usize>()
        && n > 0
    {
        return n;
    }
    cpus
}

fn has_user_linker_override(cargo_args: &[String]) -> bool {
    let matches_override = |s: &str| {
        s.contains("linker=")
            || s.contains("linker =")
            || s.contains("-fuse-ld=")
            || s.contains("--ld-path=")
    };
    if cargo_args.iter().any(|a| matches_override(a)) {
        return true;
    }
    for var in ["RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS"] {
        if let Ok(val) = std::env::var(var)
            && matches_override(&val)
        {
            return true;
        }
    }
    for (k, v) in std::env::vars() {
        let upper = k.to_ascii_uppercase();
        if upper.starts_with("CARGO_TARGET_") && upper.ends_with("_LINKER") && !v.trim().is_empty()
        {
            return true;
        }
    }
    false
}

fn has_target_flag(cargo_args: &[String]) -> bool {
    cargo_args
        .iter()
        .any(|a| a == "--target" || a.starts_with("--target="))
}

fn append_rustflag(cmd: &mut Command, flag: &str) {
    append_rustflags(cmd, &[flag]);
}

/// Add `flags` to the caller's own rustflags. Starts from this process's environment, so a later
/// call replaces what an earlier one added: flags that belong together go in one call.
fn append_rustflags(cmd: &mut Command, flags: &[&str]) {
    let (var, sep) = if std::env::var("CARGO_ENCODED_RUSTFLAGS").is_ok() {
        ("CARGO_ENCODED_RUSTFLAGS", "\x1f")
    } else {
        ("RUSTFLAGS", " ")
    };
    cmd.env(
        var,
        join_rustflags(&std::env::var(var).unwrap_or_default(), flags, sep),
    );
}

fn join_rustflags(current: &str, flags: &[&str], sep: &str) -> String {
    let mut all = current.to_string();
    for flag in flags {
        if !all.contains(flag) {
            if !all.is_empty() {
                all.push_str(sep);
            }
            all.push_str(flag);
        }
    }
    all
}

pub(crate) fn detect_windows_lld_link(toolchain: Option<&str>) -> Option<PathBuf> {
    if let Some(p) = find_on_path("lld-link.exe") {
        return Some(p);
    }
    let mut cmd = Command::new("rustc");
    if let Some(tc) = toolchain {
        cmd.arg(format!("+{tc}"));
    }
    let out = cmd.args(["--print", "sysroot"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let sysroot = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    let candidate = sysroot
        .join("lib")
        .join("rustlib")
        .join("x86_64-pc-windows-msvc")
        .join("bin")
        .join("gcc-ld")
        .join("lld-link.exe");
    candidate.is_file().then_some(candidate)
}

fn maybe_inject_fast_linker(
    cmd: &mut Command,
    cargo_args: &[String],
    toolchain: Option<&str>,
    jobs: usize,
) {
    if std::env::var("CARGO_NITRO_LINKER")
        .ok()
        .is_some_and(|v| v.eq_ignore_ascii_case("off") || v == "0")
    {
        return;
    }
    if has_user_linker_override(cargo_args) || has_target_flag(cargo_args) {
        return;
    }
    if cfg!(all(windows, target_env = "msvc")) && std::env::consts::ARCH == "x86_64" {
        if let Some(linker) =
            detect_windows_lld_link(toolchain).or_else(|| find_on_path("wild.exe"))
        {
            let escaped = linker.to_string_lossy().replace('\\', "/");
            cmd.arg("--config").arg(format!(
                "target.x86_64-pc-windows-msvc.linker=\"{escaped}\""
            ));
        }
    } else if cfg!(unix) {
        if find_on_path("mold").is_some() {
            append_rustflag(cmd, "-Clink-arg=-fuse-ld=mold");
            if jobs > 1 && std::env::var("MOLD_JOBS").is_err() {
                cmd.env("MOLD_JOBS", "1");
            }
        } else if let Some(wild) = find_on_path("wild") {
            let escaped = wild.to_string_lossy();
            append_rustflag(cmd, &format!("-Clink-arg=--ld-path={escaped}"));
        } else if find_on_path("ld.lld").is_some() {
            append_rustflag(cmd, "-Clink-arg=-fuse-ld=lld");
        }
    }
}

/// Check if `Cargo.lock` (in `start_dir` or an ancestor directory) declares package
/// `windows` at exact version `0.62.2`.
pub(crate) fn cargo_lock_has_windows_0622(start_dir: &Path) -> bool {
    let mut dir = Some(start_dir);
    while let Some(d) = dir {
        let lock = d.join("Cargo.lock");
        if lock.is_file() {
            if let Ok(content) = std::fs::read_to_string(&lock) {
                return lock_text_has_package(&content, "windows", "0.62.2");
            }
            return false;
        }
        dir = d.parent();
    }
    false
}

pub(crate) fn lock_text_has_package(content: &str, target_name: &str, target_ver: &str) -> bool {
    let mut name: Option<&str> = None;
    let mut version: Option<&str> = None;
    for raw in content.lines() {
        let line = raw.trim();
        if line == "[[package]]" {
            if name == Some(target_name) && version == Some(target_ver) {
                return true;
            }
            name = None;
            version = None;
        } else if let Some(rest) = line.strip_prefix("name = ") {
            name = rest
                .trim()
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'));
        } else if let Some(rest) = line.strip_prefix("version = ") {
            version = rest
                .trim()
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'));
        }
    }
    name == Some(target_name) && version == Some(target_ver)
}

fn prepend_env_path(cmd: &mut Command, var: &str, dir: &Path) {
    let prev = std::env::var(var).unwrap_or_default();
    let sep = if cfg!(windows) { ";" } else { ":" };
    if prev.is_empty() {
        cmd.env(var, dir);
    } else {
        cmd.env(var, format!("{}{sep}{prev}", dir.display()));
    }
}

fn append_env_path(cmd: &mut Command, var: &str, dir: &Path) {
    let prev = std::env::var(var).unwrap_or_default();
    let sep = if cfg!(windows) { ";" } else { ":" };
    if prev.is_empty() {
        cmd.env(var, dir);
    } else {
        cmd.env(var, format!("{prev}{sep}{}", dir.display()));
    }
}

/// Hard-link (or copy) `self_exe` to `<cas_dir>/bin/cachepot[.exe]` so `cc-rs` recognizes
/// `RUSTC_WRAPPER` and automatically routes C/C++ `build.rs` compiles through Cargo Nitro's CAS
/// while preserving `vswhere`/`vcvars` MSVC auto-discovery.
fn ensure_cachepot_shim(self_exe: &Path, cas_dir: &Path) -> Option<PathBuf> {
    let shim_name = if cfg!(windows) {
        "cachepot.exe"
    } else {
        "cachepot"
    };
    let shim_path = cas_dir.join("bin").join(shim_name);
    if let (Ok(sm), Ok(dm)) = (std::fs::metadata(self_exe), std::fs::metadata(&shim_path))
        && sm.len() == dm.len()
        && sm.modified().ok() == dm.modified().ok()
    {
        return Some(shim_path);
    }
    if cas::hard_link_or_copy(self_exe, &shim_path).is_ok() {
        return Some(shim_path);
    }
    None
}

fn detect_windows_rust_lld(toolchain: Option<&str>) -> Option<PathBuf> {
    let mut cmd = Command::new("rustc");
    if let Some(tc) = toolchain {
        cmd.arg(format!("+{tc}"));
    }
    let out = cmd.args(["--print", "sysroot"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let sysroot = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    let candidate = sysroot
        .join("lib")
        .join("rustlib")
        .join("x86_64-pc-windows-msvc")
        .join("bin")
        .join("rust-lld.exe");
    candidate.is_file().then_some(candidate)
}

/// A linker named `ld.lld`, the name `-fuse-ld=lld` looks for.
fn find_bundled_unix_lld(toolchain: Option<&str>) -> Option<PathBuf> {
    let mut cmd = Command::new("rustc");
    if let Some(tc) = toolchain {
        cmd.arg(format!("+{tc}"));
    }
    let out = cmd.args(["--print", "sysroot"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let sysroot = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    let host_dir = sysroot.join("lib").join("rustlib");
    if let Ok(rd) = std::fs::read_dir(host_dir) {
        for ent in rd.flatten() {
            let cand = ent.path().join("bin").join("gcc-ld").join("ld.lld");
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    find_on_path("ld.lld")
}

fn run_cargo(subcmd: &str, args: &[String]) -> i32 {
    let mut nightly_fast = false;
    let mut fast_cold = false;
    let mut fast_release = std::env::var("CARGO_NITRO_FAST_RELEASE").as_deref() == Ok("1");
    let mut force_stable = false;
    let mut lazy = false;
    let mut cranelift = false;
    let mut no_cc_cache = std::env::var("CARGO_NITRO_CC_CACHE").as_deref() == Ok("0");
    let mut driver: Option<String> = None;
    let mut windows_trimmed: Option<PathBuf> = std::env::var("CARGO_NITRO_WINDOWS_TRIMMED")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);
    let mut cargo_args = Vec::new();
    let mut is_release = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--stable" => force_stable = true,
            "--fast-release" => {
                fast_release = true;
                is_release = true;
            }
            "--no-cc-cache" => no_cc_cache = true,
            "--fast-cold" => {
                fast_cold = true;
                lazy = true;
                cranelift = true;
                nightly_fast = true;
            }
            "--nightly-fast" => nightly_fast = true,
            "--lazy" => {
                lazy = true;
                nightly_fast = true;
            }
            "--cranelift" => {
                cranelift = true;
                nightly_fast = true;
            }
            "--driver" => {
                if let Some(d) = args.get(i + 1) {
                    driver = Some(d.clone());
                    i += 1;
                }
            }
            "--windows-trimmed" => {
                if let Some(p) = args.get(i + 1) {
                    windows_trimmed = Some(PathBuf::from(p));
                    i += 1;
                }
            }
            "--release" => {
                is_release = true;
                cargo_args.push(args[i].clone());
            }
            _ => cargo_args.push(args[i].clone()),
        }
        i += 1;
    }

    if fast_release
        && !cargo_args
            .iter()
            .any(|a| a == "--release" || a == "--profile" || a.starts_with("--profile="))
    {
        cargo_args.push("--release".to_string());
    }

    let resolved_driver = resolve_driver_path(driver.as_deref());

    // Defer spawning `rustup toolchain list` when stable/release is explicitly requested so
    // non-nightly builds avoid unnecessary subprocess overhead.
    let skip_nightly_probe = force_stable
        || is_release
        || (subcmd == "clippy" && !nightly_fast)
        || (std::env::var("CARGO_NITRO_DEFAULT_STABLE").as_deref() == Ok("1") && !nightly_fast);
    let resolved_nightly = if skip_nightly_probe {
        None
    } else {
        resolve_nightly_toolchain()
    };

    // Default dev builds to the fast-cold stack (nitro-driver + Cranelift + opt-level=0/debug=0
    // + -Zthreads) whenever both nitro-driver and a nightly toolchain are installed.
    // Pass `--stable` or `--release` (or set CARGO_NITRO_DEFAULT_STABLE=1) to stay on stock stable.
    let explicit_mode =
        force_stable || is_release || nightly_fast || lazy || cranelift || driver.is_some();
    if !explicit_mode
        && subcmd != "clippy"
        && std::env::var("CARGO_NITRO_DEFAULT_STABLE").as_deref() != Ok("1")
        && resolved_driver.is_some()
        && resolved_nightly.is_some()
    {
        fast_cold = true;
        lazy = true;
        cranelift = true;
        nightly_fast = true;
    }

    let self_exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("cargo-nitro: cannot locate own exe: {e}");
            return 1;
        }
    };

    let use_nightly = nightly_fast && !is_release && !force_stable && resolved_nightly.is_some();
    let chosen_toolchain = resolved_nightly
        .clone()
        .unwrap_or_else(|| "nightly".to_string());
    let mut cmd = if use_nightly {
        // Always route `+{toolchain}` through the `rustup` proxy (or `rustup run`) because
        // `CARGO` may point directly at a toolchain's `cargo.exe` inside cargo subcommands/tests.
        let mut c = Command::new("rustup");
        c.arg("run").arg(&chosen_toolchain).arg("cargo");
        c
    } else {
        let cargo_bin = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        Command::new(cargo_bin)
    };
    if use_nightly {
        if std::env::var("CARGO_NITRO_EMBED_METADATA").as_deref() != Ok("0") {
            cmd.arg("-Z").arg("embed-metadata");
        }
        if std::env::var("CARGO_NITRO_CHECKSUM_FRESHNESS").as_deref() != Ok("0") {
            cmd.arg("-Z").arg("checksum-freshness");
        }
    }
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let jobs = parse_cargo_jobs(&cargo_args, cpus);

    cmd.arg(subcmd);

    // Optional user-supplied trimmed `windows 0.62.2` crate path.
    if let Some(wt_path) = windows_trimmed {
        let already_patched = cargo_args
            .iter()
            .any(|a| a.contains("patch.crates-io.windows.path"));
        if !already_patched
            && let Ok(cwd) = std::env::current_dir()
            && cargo_lock_has_windows_0622(&cwd)
        {
            if wt_path.join("Cargo.toml").is_file() {
                let toml_path = wt_path.to_string_lossy().replace('\\', "/");
                cmd.arg("--config")
                    .arg(format!("patch.crates-io.windows.path=\"{toml_path}\""));
            } else {
                eprintln!(
                    "cargo-nitro: --windows-trimmed skipped (Cargo.toml not found in {})",
                    wt_path.display()
                );
            }
        }
    }

    cmd.args(&cargo_args);
    let cas_dir_for_shim = cas::default_cas_dir(None);
    let wrapper_exe = if !no_cc_cache {
        ensure_cachepot_shim(&self_exe, &cas_dir_for_shim).unwrap_or_else(|| self_exe.clone())
    } else {
        cmd.env("CARGO_NITRO_CC_CACHE", "0");
        self_exe.clone()
    };
    cmd.env("RUSTC_WRAPPER", &wrapper_exe);

    if fast_release && is_release {
        cmd.env("CARGO_NITRO_FAST_RELEASE", "1");
        let lld_path = if cfg!(all(windows, target_env = "msvc")) {
            detect_windows_rust_lld(None).or_else(|| detect_windows_lld_link(None))
        } else {
            find_bundled_unix_lld(None)
        };
        if let Some(lld) = lld_path {
            let thinlto_dir = cas_dir_for_shim.join("thinlto");
            let _ = std::fs::create_dir_all(&thinlto_dir);
            cmd.env("CARGO_NITRO_THINLTO_CACHE_DIR", &thinlto_dir);
            if !has_user_linker_override(&cargo_args) && !has_target_flag(&cargo_args) {
                if cfg!(all(windows, target_env = "msvc")) && std::env::consts::ARCH == "x86_64" {
                    let escaped = lld.to_string_lossy().replace('\\', "/");
                    cmd.arg("--config").arg(format!(
                        "target.x86_64-pc-windows-msvc.linker=\"{escaped}\""
                    ));
                } else if cfg!(unix) {
                    // GCC has no `--ld-path`; `-B` plus `-fuse-ld` works for GCC and Clang.
                    let dir = lld.parent().unwrap_or(&lld).display();
                    append_rustflags(
                        &mut cmd,
                        &[&format!("-Clink-arg=-B{dir}"), "-Clink-arg=-fuse-ld=lld"],
                    );
                }
            }
        } else {
            eprintln!(
                "cargo-nitro: warning: matching lld not found; --fast-release falling back to -C lto=thin without ThinLTO cache"
            );
            cmd.env_remove("CARGO_NITRO_THINLTO_CACHE_DIR");
        }
    }

    // Precompute `rustc -vV` digest once in the launcher so child wrapper invocations
    // never spawn `rustc -vV` per crate across large workspaces.
    let use_custom_driver = use_nightly && (lazy || driver.is_some());
    if !use_custom_driver {
        let cas_dir = cas::default_cas_dir(None);
        let tc_opt = use_nightly.then_some(chosen_toolchain.as_str());
        if let Some(rustc_path) = resolve_rustc_path(tc_opt) {
            let rustc_str = rustc_path.to_string_lossy();
            if let Ok(digest) = cas::rustc_version_digest(&rustc_str, &cas_dir) {
                cmd.env("CARGO_NITRO_RUSTC_VER_HASH", digest);
            }
        } else if use_nightly {
            if let Ok(out) = Command::new("rustc")
                .arg(format!("+{chosen_toolchain}"))
                .arg("-vV")
                .output()
                && out.status.success()
            {
                let mut h = crate::hash::Hasher::new();
                h.update(&out.stdout);
                cmd.env("CARGO_NITRO_RUSTC_VER_HASH", h.finalize_hex());
            }
        } else if let Ok(digest) = cas::rustc_version_digest("rustc", &cas_dir) {
            cmd.env("CARGO_NITRO_RUSTC_VER_HASH", digest);
        }
    }

    if use_nightly && (lazy || driver.is_some()) {
        if let Some(drv) = resolved_driver {
            cmd.env("CARGO_NITRO_DRIVER", &drv);
            if lazy {
                cmd.env("CARGO_NITRO_LAZY", "1");
            }
            if cranelift {
                cmd.env("CARGO_NITRO_CRANELIFT", "1");
            }
            if std::env::var("CARGO_NITRO_EARLY_CUTOFF").as_deref() != Ok("0") {
                cmd.env("CARGO_NITRO_EARLY_CUTOFF", "1");
                // Early cutoff + CAS replaces Cargo's per-crate incremental dir and avoids
                // rustc `verify_ich` panics when an upstream crate keeps the same interface SVH.
                cmd.env("CARGO_INCREMENTAL", "0");
            }
            if std::env::var("CARGO_NITRO_HINT_UNUSED").as_deref() != Ok("0") {
                cmd.env("CARGO_NITRO_HINT_UNUSED", "1");
            }
            if std::env::var("CARGO_NITRO_MIR_OPT0").as_deref() != Ok("0") {
                cmd.env("CARGO_NITRO_MIR_OPT0", "1");
            }
            if std::env::var("CARGO_NITRO_LINK_ONLY").as_deref() != Ok("0") {
                cmd.env("CARGO_NITRO_LINK_ONLY", "1");
            }
            if subcmd == "check" && std::env::var("CARGO_NITRO_STUB_CHECK").as_deref() != Ok("0") {
                let marker = std::env::var_os("CARGO_TARGET_DIR")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from("target"))
                    .join(".cargo-nitro-last-check");
                if let Ok(raw) = std::fs::read_to_string(&marker)
                    && raw.trim().parse::<u128>().is_ok()
                {
                    cmd.env("CARGO_NITRO_STUB_CHECK", "1");
                    cmd.env("CARGO_NITRO_CHECK_SINCE_NANOS", raw.trim());
                }
            }
            if fast_cold {
                cmd.env("CARGO_NITRO_FORCE_OPT0", "1");
                if std::env::var("CARGO_NITRO_THREADS").is_err() {
                    // Avoid oversubscribing CPUs when Cargo already runs many parallel crate jobs.
                    let threads = if jobs >= cpus.div_ceil(2) {
                        1
                    } else {
                        (cpus / jobs.max(1)).clamp(1, 8)
                    };
                    cmd.env("CARGO_NITRO_THREADS", threads.to_string());
                }
                // Pass opt-level=0 / debug=0 at Cargo level so build scripts & cc see dev settings
                // (do NOT touch build-override — repos with heavy build.rs scripts need it fast).
                for cfg in [
                    "profile.dev.opt-level=0",
                    "profile.dev.debug=0",
                    "profile.dev.package.\"*\".opt-level=0",
                    "profile.dev.package.\"*\".debug=0",
                ] {
                    cmd.arg("--config").arg(cfg);
                }
                if cfg!(windows) && std::env::var("CFLAGS_x86_64_pc_windows_msvc").is_err() {
                    cmd.env("CFLAGS_x86_64_pc_windows_msvc", "/Od");
                }
            }
            // Expose the nightly sysroot runtime library directory so `nitro-driver` can load
            // `rustc_driver` on Windows (PATH), Linux (LD_LIBRARY_PATH), and macOS
            // (`DYLD_FALLBACK_LIBRARY_PATH` to avoid dyld interposition overhead).
            if let Some(sysroot) = nightly_sysroot(&chosen_toolchain) {
                let bin_dir = sysroot.join("bin");
                let lib_dir = sysroot.join("lib");
                if cfg!(windows) {
                    if bin_dir.is_dir() {
                        append_env_path(&mut cmd, "PATH", &bin_dir);
                    }
                } else if cfg!(target_os = "macos") {
                    if lib_dir.is_dir() {
                        prepend_env_path(&mut cmd, "DYLD_FALLBACK_LIBRARY_PATH", &lib_dir);
                    }
                } else if lib_dir.is_dir() {
                    prepend_env_path(&mut cmd, "LD_LIBRARY_PATH", &lib_dir);
                }
            }
        } else {
            eprintln!("cargo-nitro: warning: nitro-driver not found; running stock rustc");
        }
    } else if use_nightly && cranelift {
        let already_set = std::env::var("CARGO_ENCODED_RUSTFLAGS")
            .ok()
            .is_some_and(|v| v.contains("codegen-backend"))
            || std::env::var("RUSTFLAGS")
                .ok()
                .is_some_and(|v| v.contains("codegen-backend"));
        if !already_set {
            append_rustflag(&mut cmd, "-Zcodegen-backend=cranelift");
        }
    }

    if !is_release && !force_stable {
        let tc_opt = use_nightly.then_some(chosen_toolchain.as_str());
        maybe_inject_fast_linker(&mut cmd, &cargo_args, tc_opt, jobs);
    }

    let show_summary = matches!(subcmd, "build" | "test" | "check" | "run")
        && std::env::var("CARGO_NITRO_SUMMARY").as_deref() != Ok("0")
        && !cargo_args.iter().any(|a| {
            a == "--quiet"
                || a == "-q"
                || a == "--message-format=json"
                || a.starts_with("--message-format=json")
        });
    let existing_stats_file = std::env::var("CARGO_NITRO_STATS_FILE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);
    let (stats_path, stats_offset, is_temp_stats) = if show_summary {
        if let Some(p) = existing_stats_file {
            let offset = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
            (Some(p), offset, false)
        } else {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let tmp = std::env::temp_dir().join(format!(
                "cargo-nitro-stats-{}-{nanos}.log",
                std::process::id()
            ));
            cmd.env("CARGO_NITRO_STATS_FILE", &tmp);
            (Some(tmp), 0, true)
        }
    } else {
        (None, 0, false)
    };
    let start_time = std::time::Instant::now();

    let code = match cmd.status() {
        Ok(s) => s.code().unwrap_or(1),
        Err(e) => {
            eprintln!("cargo-nitro: failed to run cargo: {e}");
            1
        }
    };
    let elapsed = start_time.elapsed();
    if let Some(ref sp) = stats_path {
        if let Ok(bytes) = std::fs::read(sp) {
            let slice = if (stats_offset as usize) < bytes.len() {
                &bytes[stats_offset as usize..]
            } else {
                &[]
            };
            let content = String::from_utf8_lossy(slice);
            let mut hits = 0usize;
            let mut misses = 0usize;
            let mut link_only = 0usize;
            let mut cc_hits = 0usize;
            let mut cc_misses = 0usize;
            for line in content.lines() {
                match line.split_whitespace().next() {
                    Some("HIT") => hits += 1,
                    Some("MISS") => misses += 1,
                    Some("LINK-ONLY") => link_only += 1,
                    Some("CC-HIT") => cc_hits += 1,
                    Some("CC-MISS") => cc_misses += 1,
                    _ => {}
                }
            }
            let total = hits + misses + link_only + cc_hits + cc_misses;
            if total > 0 {
                eprintln!(
                    "cargo-nitro: {hits} HIT · {misses} MISS · {link_only} LINK-ONLY · {cc_hits} CC-HIT ({:.2}s)",
                    elapsed.as_secs_f64()
                );
            }
        }
        if is_temp_stats {
            let _ = std::fs::remove_file(sp);
        }
    }
    if code == 0
        && subcmd == "check"
        && use_custom_driver
        && std::env::var("CARGO_NITRO_STUB_CHECK").as_deref() != Ok("0")
    {
        let tgt = std::env::var_os("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("target"));
        let _ = std::fs::create_dir_all(&tgt);
        let now_nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let _ = std::fs::write(
            tgt.join(".cargo-nitro-last-check"),
            format!("{now_nanos}\n"),
        );
    }
    cas::maybe_auto_prune(&cas::default_cas_dir(None));
    code
}

#[cfg(test)]
mod rustflag_tests {
    use super::join_rustflags;

    #[test]
    fn flags_added_together_are_all_kept() {
        assert_eq!(join_rustflags("", &["-a", "-b"], " "), "-a -b");
        assert_eq!(join_rustflags("-x", &["-a", "-x"], "\x1f"), "-x\x1f-a");
    }
}
