//! High-level Cargo launcher (`cargo ferrojet build|test|check|run|clippy|status|cache-prune|cache-clear`).
//! Pure CPU, zero external dependencies. Works zero-config on stable Rust as a SHA-256 build cache,
//! and automatically unlocks 3x-5x faster cold dev builds when `ferrojet-driver` + nightly are installed.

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
                "cargo-ferrojet CAS: {}\n  primary keys:      {}\n  stored entries:    {}\n  stored bytes:      {:.2} MiB\n  max cap:           {}\n  ferrojet-driver:   {}\n  nightly toolchain: {}",
                dir.display(),
                st.primary_buckets,
                st.total_entries,
                st.total_bytes as f64 / (1024.0 * 1024.0),
                cap_label,
                driver_status,
                nightly_status,
            );
            0
        }
        "cache-prune" => {
            let dir = cas::default_cas_dir(None);
            let cap = cas::max_cache_bytes();
            match cas::prune_to_limit(&dir, cap) {
                Ok((removed, freed)) => {
                    let st = cas::stats(&dir);
                    let cap_label = if cap == 0 {
                        "unlimited".to_string()
                    } else {
                        format!("{:.2} GiB", cap as f64 / (1024.0 * 1024.0 * 1024.0))
                    };
                    println!(
                        "cargo-ferrojet: pruned {} entries ({:.2} MiB freed), remaining {:.2} MiB / {}",
                        removed,
                        freed as f64 / (1024.0 * 1024.0),
                        st.total_bytes as f64 / (1024.0 * 1024.0),
                        cap_label,
                    );
                    0
                }
                Err(e) => {
                    eprintln!("cargo-ferrojet: prune failed: {e}");
                    1
                }
            }
        }
        "cache-clear" => {
            let dir = cas::default_cas_dir(None);
            match cas::clear(&dir) {
                Ok(()) => {
                    println!("cargo-ferrojet: cleared {}", dir.display());
                    0
                }
                Err(e) => {
                    eprintln!("cargo-ferrojet: clear failed: {e}");
                    1
                }
            }
        }
        "build" | "test" | "check" | "run" | "clippy" => run_cargo(subcmd, args),
        other => {
            eprintln!("cargo-ferrojet: unknown subcommand '{other}' (expected build|test|check|run|clippy|status|cache-prune|cache-clear)");
            2
        }
    }
}

fn driver_bin_name() -> &'static str {
    if cfg!(windows) {
        "ferrojet-driver.exe"
    } else {
        "ferrojet-driver"
    }
}

/// Locate `ferrojet-driver`:
/// 1. Explicit `--driver` flag if provided and exists.
/// 2. `FERROJET_DRIVER` env var if non-empty and exists.
/// 3. Sibling binary next to `cargo-ferrojet`.
/// 4. `PATH` lookup.
pub(crate) fn resolve_driver_path(explicit: Option<&str>) -> Option<PathBuf> {
    if let Some(d) = explicit {
        let p = PathBuf::from(d);
        if p.is_file() {
            return Some(p);
        }
        return None;
    }
    if let Ok(env_d) = std::env::var("FERROJET_DRIVER")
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

/// Resolve the nightly toolchain to use with `ferrojet-driver` / Cranelift:
/// 1. `FERROJET_TOOLCHAIN` env var if installed.
/// 2. `nightly-2026-12-21` if installed.
/// 3. `nightly` if installed.
pub(crate) fn resolve_nightly_toolchain() -> Option<String> {
    if let Ok(tc) = std::env::var("FERROJET_TOOLCHAIN")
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

/// Resolve the real full `rustc` executable path via `rustup which` (with optional toolchain)
/// or `PATH` lookup so `cas::rustc_version_digest` can stat the binary and populate the disk cache
/// on both Windows and Linux.
pub(crate) fn resolve_rustc_path(toolchain: Option<&str>) -> Option<PathBuf> {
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
            name = rest.trim().strip_prefix('"').and_then(|s| s.strip_suffix('"'));
        } else if let Some(rest) = line.strip_prefix("version = ") {
            version = rest.trim().strip_prefix('"').and_then(|s| s.strip_suffix('"'));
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

fn run_cargo(subcmd: &str, args: &[String]) -> i32 {
    let mut nightly_fast = false;
    let mut fast_cold = false;
    let mut force_stable = false;
    let mut lazy = false;
    let mut cranelift = false;
    let mut driver: Option<String> = None;
    let mut windows_trimmed: Option<PathBuf> = std::env::var("FERROJET_WINDOWS_TRIMMED")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);
    let mut cargo_args = Vec::new();
    let mut is_release = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--stable" => force_stable = true,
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

    let resolved_driver = resolve_driver_path(driver.as_deref());
    let resolved_nightly = resolve_nightly_toolchain();

    // Default dev builds to the fast-cold stack (ferrojet-driver + Cranelift + opt-level=0/debug=0
    // + -Zthreads) whenever both ferrojet-driver and a nightly toolchain are installed.
    // Pass `--stable` or `--release` (or set FERROJET_DEFAULT_STABLE=1) to stay on stock stable.
    let explicit_mode = force_stable || is_release || nightly_fast || lazy || cranelift || driver.is_some();
    if !explicit_mode
        && subcmd != "clippy"
        && std::env::var("FERROJET_DEFAULT_STABLE").as_deref() != Ok("1")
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
            eprintln!("cargo-ferrojet: cannot locate own exe: {e}");
            return 1;
        }
    };

    let mut cmd = Command::new("cargo");
    let use_nightly = nightly_fast && !is_release && !force_stable && resolved_nightly.is_some();
    let chosen_toolchain = resolved_nightly.clone().unwrap_or_else(|| "nightly".to_string());

    if use_nightly {
        cmd.arg(format!("+{chosen_toolchain}"));
    }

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
                    "cargo-ferrojet: --windows-trimmed skipped (Cargo.toml not found in {})",
                    wt_path.display()
                );
            }
        }
    }

    cmd.args(&cargo_args);
    cmd.env("RUSTC_WRAPPER", &self_exe);

    // Precompute `rustc -vV` digest once in the launcher so child wrapper invocations
    // never spawn `rustc -vV` per crate across large workspaces.
    let use_custom_driver = use_nightly && (lazy || driver.is_some());
    if !use_custom_driver {
        let cas_dir = cas::default_cas_dir(None);
        let tc_opt = use_nightly.then_some(chosen_toolchain.as_str());
        if let Some(rustc_path) = resolve_rustc_path(tc_opt) {
            let rustc_str = rustc_path.to_string_lossy();
            if let Ok(digest) = cas::rustc_version_digest(&rustc_str, &cas_dir) {
                cmd.env("FERROJET_RUSTC_VER_HASH", digest);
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
                cmd.env("FERROJET_RUSTC_VER_HASH", h.finalize_hex());
            }
        } else if let Ok(digest) = cas::rustc_version_digest("rustc", &cas_dir) {
            cmd.env("FERROJET_RUSTC_VER_HASH", digest);
        }
    }

    if use_nightly && (lazy || driver.is_some()) {
        if let Some(drv) = resolved_driver {
            cmd.env("FERROJET_DRIVER", &drv);
            if lazy {
                cmd.env("FERROJET_LAZY", "1");
            }
            if cranelift {
                cmd.env("FERROJET_CRANELIFT", "1");
            }
            if fast_cold {
                cmd.env("FERROJET_FORCE_OPT0", "1");
                if std::env::var("FERROJET_THREADS").is_err() {
                    let cpus = std::thread::available_parallelism()
                        .map(|n| n.get())
                        .unwrap_or(4);
                    let threads = (cpus / 4).clamp(4, 8);
                    cmd.env("FERROJET_THREADS", threads.to_string());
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
            // Expose the nightly sysroot runtime library directory so `ferrojet-driver` can load
            // `rustc_driver` on Windows (PATH), Linux (LD_LIBRARY_PATH), and macOS (DYLD_LIBRARY_PATH).
            if let Some(sysroot) = nightly_sysroot(&chosen_toolchain) {
                let bin_dir = sysroot.join("bin");
                let lib_dir = sysroot.join("lib");
                if cfg!(windows) {
                    if bin_dir.is_dir() {
                        append_env_path(&mut cmd, "PATH", &bin_dir);
                    }
                } else if cfg!(target_os = "macos") {
                    if lib_dir.is_dir() {
                        prepend_env_path(&mut cmd, "DYLD_LIBRARY_PATH", &lib_dir);
                    }
                } else if lib_dir.is_dir() {
                    prepend_env_path(&mut cmd, "LD_LIBRARY_PATH", &lib_dir);
                }
            }
        } else {
            eprintln!("cargo-ferrojet: warning: ferrojet-driver not found; running stock rustc");
        }
    } else if use_nightly && cranelift {
        let mut flags = std::env::var("RUSTFLAGS").unwrap_or_default();
        if !flags.contains("codegen-backend") {
            if !flags.is_empty() {
                flags.push(' ');
            }
            flags.push_str("-Zcodegen-backend=cranelift");
        }
        cmd.env("RUSTFLAGS", flags);
    }

    let code = match cmd.status() {
        Ok(s) => s.code().unwrap_or(1),
        Err(e) => {
            eprintln!("cargo-ferrojet: failed to run cargo: {e}");
            1
        }
    };
    let _ = cas::prune_to_limit(&cas::default_cas_dir(None), cas::max_cache_bytes());
    code
}
