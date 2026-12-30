//! `nitro-driver`: Optional CPU-only nightly `rustc` driver for Cargo Nitro.
//!
//! Capabilities (all opt-in via env vars, safe by default):
//! - `CARGO_NITRO_LAZY=1`:
//!   * Skips redundant `mir_borrowck` on already-verified third-party crates.io dependencies
//!     (detected via `--cap-lints allow`), while preserving consts/statics/anon-consts and
//!     opaque return types (`async fn` / `-> impl Trait`).
//!   * First-party workspace crates ALWAYS run full real borrow checking.
//!   * Set `CARGO_NITRO_STRICT_BORROWCK=1` to keep borrow checking on dependencies too.
//! - `CARGO_NITRO_CRANELIFT=1`:
//!   * On unoptimized debug builds (`opt-level=0`, no LTO), routes codegen to Cranelift
//!     (`-Zcodegen-backend=cranelift`) while automatically keeping LLVM for any crate
//!     whose `src/` or `OUT_DIR` uses `global_asm!` or `naked_asm!`.
//! - `CARGO_NITRO_FORCE_OPT0=1`:
//!   * Forces `opt-level=0` (and `debuginfo=0` on deps) on non-LTO dev builds.
//! - `CARGO_NITRO_THREADS=N`:
//!   * Enables parallel rustc frontend (`-Zthreads=N`).
//! - `CARGO_NITRO_ITEMS_ONLY=1`:
//!   * Stops right after item/type analysis for ultra-fast signature/type checking.
//! - `CARGO_NITRO_EARLY_CUTOFF=1`:
//!   * Computes an interface-only SVH for eligible debug non-proc-macro `rlib`/`lib` crates,
//!     disables `metadata_crate_hash` and `inline_mir`, overrides `crate_hash`, and writes
//!     `lib<crate><extra>.nitro-svh` so downstream crates skip recompilation on body-only edits.
//! - `CARGO_NITRO_STUB_CHECK=1`:
//!   * During metadata-only `check` on workspace crates, installs `StubbingFileLoader` to
//!     stub unchanged sibling `.rs` concrete function bodies to `{ loop {} }` in RAM.
//! - `CARGO_NITRO_LOG=1` / `CARGO_NITRO_LOG_LLVM=1`:
//!   * Logs per-crate timing, skipped dep borrowck count, stubbed file count, and LLVM fallbacks to stderr.

#![feature(rustc_private)]

extern crate rustc_data_structures;
extern crate rustc_driver;
extern crate rustc_errors;
extern crate rustc_hir;
extern crate rustc_interface;
extern crate rustc_middle;
extern crate rustc_session;
extern crate rustc_span;

mod early_cutoff;
mod stub_loader;

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

use rustc_data_structures::fingerprint::Fingerprint;
use rustc_data_structures::fx::FxIndexMap;
use rustc_data_structures::svh::Svh;
use rustc_driver::{Callbacks, Compilation};
use rustc_errors::ErrorGuaranteed;
use rustc_interface::interface;
use rustc_middle::query::LocalCrate;
use rustc_middle::ty::{DefinitionSiteHiddenType, TyCtxt};
use rustc_middle::util::Providers;
use rustc_session::config::OptLevel;
use rustc_span::def_id::LocalDefId;

type BorrowckRet<'tcx> =
    Result<&'tcx FxIndexMap<LocalDefId, DefinitionSiteHiddenType<'tcx>>, ErrorGuaranteed>;
type OrigMirBorrowck<'tcx> = fn(TyCtxt<'tcx>, LocalDefId) -> BorrowckRet<'tcx>;

static IS_DEP_CRATE: AtomicBool = AtomicBool::new(false);
static SKIP_DEP_BORROWCK: AtomicBool = AtomicBool::new(false);
static SKIPPED_BORROWCK: AtomicUsize = AtomicUsize::new(0);
static ORIG_MIR_BORROWCK: OnceLock<usize> = OnceLock::new();
static EARLY_CUTOFF_ACTIVE: AtomicBool = AtomicBool::new(false);
static OVERRIDE_SVH_LO: AtomicU64 = AtomicU64::new(0);
static OVERRIDE_SVH_HI: AtomicU64 = AtomicU64::new(0);
static LOGGED_SUMMARY: AtomicBool = AtomicBool::new(false);

fn env_on(name: &str) -> bool {
    std::env::var(name).as_deref() == Ok("1")
}

fn env_off(name: &str) -> bool {
    std::env::var(name).as_deref() == Ok("0")
}

fn has_z_flag(args: &[String], name: &str) -> bool {
    let mut i = 0;
    while i < args.len() {
        let val = if args[i] == "-Z" {
            args.get(i + 1).map(|s| s.as_str()).unwrap_or("")
        } else if let Some(rest) = args[i].strip_prefix("-Z") {
            rest
        } else {
            ""
        };
        if val == name {
            return true;
        }
        if let Some(v) = val.strip_prefix(name).and_then(|r| r.strip_prefix('='))
            && matches!(v, "yes" | "y" | "true" | "1" | "")
        {
            return true;
        }
        i += 1;
    }
    false
}

fn is_dep_args(args: &[String]) -> bool {
    if env_on("CARGO_NITRO_DEP") {
        return true;
    }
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

fn is_non_x86_64_arch_path(path: &std::path::Path) -> bool {
    let lower = path.to_string_lossy().to_ascii_lowercase();
    const OTHER_ARCHES: &[&str] = &[
        "aarch64",
        "arm64",
        "armv7",
        "arm.rs",
        "/arm/",
        "\\arm\\",
        "riscv",
        "wasm",
        "mips",
        "s390x",
        "powerpc",
        "ppc64",
        "loongarch",
        "sparc",
    ];
    OTHER_ARCHES.iter().any(|tok| lower.contains(tok))
}

fn code_has_unsupported_asm(bytes: &[u8], strict: bool) -> bool {
    if !strict {
        return bytes.windows(11).any(|w| w == b"global_asm!")
            || bytes.windows(10).any(|w| w == b"naked_asm!");
    }
    let text = String::from_utf8_lossy(bytes);
    for line in text.lines() {
        let code = line.split("//").next().unwrap_or("");
        if code.contains("global_asm!") || code.contains("naked_asm!") {
            return true;
        }
    }
    false
}

fn dir_has_unsupported_asm(dir: &std::path::Path, depth: usize, strict: bool) -> Option<String> {
    if depth == 0 {
        return None;
    }
    let rd = std::fs::read_dir(dir).ok()?;
    for ent in rd.flatten() {
        let path = ent.path();
        if strict && is_non_x86_64_arch_path(&path) {
            continue;
        }
        if path.is_dir() {
            if let Some(hit) = dir_has_unsupported_asm(&path, depth - 1, strict) {
                return Some(hit);
            }
        } else if path.extension().is_some_and(|e| e == "rs")
            && let Ok(bytes) = std::fs::read(&path)
            && code_has_unsupported_asm(&bytes, strict)
        {
            return Some(path.to_string_lossy().to_string());
        }
    }
    None
}

/// Cranelift does not always emit symbols for `global_asm!` / `naked_asm!` blocks
/// (e.g. SIMD dispatch tables generated into `OUT_DIR`). Keep LLVM for ONLY those crates.
fn find_unsupported_cranelift_asm(args: &[String], strict: bool) -> Option<String> {
    if let Ok(out_dir) = std::env::var("OUT_DIR") {
        let p = std::path::Path::new(&out_dir);
        if p.is_dir()
            && let Some(hit) = dir_has_unsupported_asm(p, 2, strict)
        {
            return Some(hit);
        }
    }
    if let Some(src) = args.iter().find(|a| a.ends_with(".rs"))
        && let Some(parent) = std::path::Path::new(src).parent()
        && parent.is_dir()
        && let Some(hit) = dir_has_unsupported_asm(parent, 2, strict)
    {
        return Some(hit);
    }
    None
}

fn find_crate_name(args: &[String]) -> &str {
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--crate-name" {
            return args.get(i + 1).map(|s| s.as_str()).unwrap_or("?");
        }
        if let Some(v) = args[i].strip_prefix("--crate-name=") {
            return v;
        }
        i += 1;
    }
    "?"
}

fn has_flag(args: &[String], needle: &str) -> bool {
    args.iter().any(|a| a.contains(needle))
}

fn has_lto(args: &[String]) -> bool {
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let val = if a == "-C" {
            args.get(i + 1).map(|s| s.as_str()).unwrap_or("")
        } else if let Some(rest) = a.strip_prefix("-C") {
            rest
        } else {
            ""
        };
        if let Some(lto) = val.strip_prefix("lto=")
            && lto != "off"
            && lto != "no"
            && lto != "false"
        {
            return true;
        }
        i += 1;
    }
    false
}

fn is_debug_no_lto(args: &[String]) -> bool {
    let mut opt_level_nonzero = false;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let val = if a == "-C" {
            args.get(i + 1).map(|s| s.as_str()).unwrap_or("")
        } else if let Some(rest) = a.strip_prefix("-C") {
            rest
        } else {
            ""
        };
        if let Some(opt) = val.strip_prefix("opt-level=")
            && opt != "0"
        {
            opt_level_nonzero = true;
        }
        i += 1;
    }
    !opt_level_nonzero && !has_lto(args)
}

/// Rewrite `-C opt-level=<nonzero>` to `opt-level=0`, and on external deps replace
/// `-C debuginfo=<x>` with `debuginfo=0` (and append `debuginfo=0` if absent).
fn apply_force_opt0(args: &mut Vec<String>, is_dep: bool) {
    let mut saw_opt = false;
    let mut saw_dbg = false;
    let mut i = 0;
    while i < args.len() {
        if args[i] == "-C"
            && let Some(val) = args.get_mut(i + 1)
        {
            if val.starts_with("opt-level=") {
                *val = "opt-level=0".to_string();
                saw_opt = true;
            } else if is_dep && val.starts_with("debuginfo=") {
                *val = "debuginfo=0".to_string();
                saw_dbg = true;
            }
            i += 2;
            continue;
        }
        if args[i].starts_with("-Copt-level=") {
            args[i] = "-Copt-level=0".to_string();
            saw_opt = true;
        } else if is_dep && args[i].starts_with("-Cdebuginfo=") {
            args[i] = "-Cdebuginfo=0".to_string();
            saw_dbg = true;
        }
        i += 1;
    }
    if !saw_opt {
        args.push("-C".to_string());
        args.push("opt-level=0".to_string());
    }
    if is_dep && !saw_dbg {
        args.push("-C".to_string());
        args.push("debuginfo=0".to_string());
    }
}

fn nitro_mir_borrowck<'tcx>(tcx: TyCtxt<'tcx>, def_id: LocalDefId) -> BorrowckRet<'tcx> {
    if SKIP_DEP_BORROWCK.load(Ordering::Relaxed) {
        // Fast skip only for external dependency crates when body has no const/static eval
        // or opaque return type (`async fn` / `-> impl Trait`) that feeds into item types.
        let def_kind = tcx.def_kind(def_id);
        let needs_real = matches!(
            def_kind,
            rustc_hir::def::DefKind::Const { .. }
                | rustc_hir::def::DefKind::AssocConst { .. }
                | rustc_hir::def::DefKind::Static { .. }
                | rustc_hir::def::DefKind::AnonConst
        ) || !tcx.opaque_types_defined_by(def_id).is_empty();
        if !needs_real {
            SKIPPED_BORROWCK.fetch_add(1, Ordering::Relaxed);
            return Ok(tcx.arena.alloc(FxIndexMap::default()));
        }
    }
    let ptr = *ORIG_MIR_BORROWCK.get().expect("orig mir_borrowck saved");
    // SAFETY: `ptr` was captured once in `override_queries` from `providers.queries.mir_borrowck`,
    // which has the exact `OrigMirBorrowck<'tcx>` function pointer ABI across lifetimes.
    let orig: OrigMirBorrowck<'tcx> = unsafe { std::mem::transmute(ptr) };
    orig(tcx, def_id)
}

fn nitro_crate_hash(_tcx: TyCtxt<'_>, _cnum: LocalCrate) -> Svh {
    let lo = OVERRIDE_SVH_LO.load(Ordering::Relaxed);
    let hi = OVERRIDE_SVH_HI.load(Ordering::Relaxed);
    Svh::new(Fingerprint::new(lo, hi))
}

fn override_queries(_session: &rustc_session::Session, providers: &mut Providers) {
    if SKIP_DEP_BORROWCK.load(Ordering::Relaxed) {
        let orig = providers.queries.mir_borrowck;
        let _ = ORIG_MIR_BORROWCK.set(orig as usize);
        providers.queries.mir_borrowck = nitro_mir_borrowck;
    }
    if EARLY_CUTOFF_ACTIVE.load(Ordering::Relaxed) {
        providers.queries.crate_hash = nitro_crate_hash;
    }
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

fn is_rlib_only(args: &[String]) -> bool {
    let mut types = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--crate-type"
            && let Some(v) = args.get(i + 1)
        {
            types.extend(v.split(','));
            i += 2;
            continue;
        }
        if let Some(v) = args[i].strip_prefix("--crate-type=") {
            types.extend(v.split(','));
        }
        i += 1;
    }
    !types.is_empty() && types.iter().all(|t| matches!(*t, "rlib" | "lib"))
}

fn is_metadata_only(args: &[String]) -> bool {
    let mut saw_emit = false;
    let mut has_metadata = false;
    let mut has_codegen = false;
    let mut i = 0;
    while i < args.len() {
        let val = if let Some(v) = args[i].strip_prefix("--emit=") {
            Some(v)
        } else if args[i] == "--emit" {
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

struct NitroCallbacks {
    start: Instant,
    is_dep: bool,
    hint_unused: bool,
    items_only: bool,
    log: bool,
    stub_src_dir: Option<PathBuf>,
    stub_since_nanos: Option<u128>,
    stub_edited_files: HashSet<PathBuf>,
    stubbed_count: Arc<AtomicUsize>,
}

impl Callbacks for NitroCallbacks {
    fn config(&mut self, config: &mut interface::Config) {
        if config.opts.optimize == OptLevel::No && self.hint_unused && self.is_dep {
            config.opts.unstable_opts.hint_mostly_unused = true;
        }
        let early_cutoff = EARLY_CUTOFF_ACTIVE.load(Ordering::Relaxed);
        if early_cutoff {
            config.opts.unstable_opts.metadata_crate_hash = false;
            config.opts.unstable_opts.inline_mir = Some(false);
        }
        if SKIP_DEP_BORROWCK.load(Ordering::Relaxed) || early_cutoff {
            config.override_queries = Some(override_queries);
        }
        if let Some(src_dir) = self.stub_src_dir.take() {
            config.file_loader = Some(Box::new(stub_loader::StubbingFileLoader::new(
                src_dir,
                self.stub_since_nanos,
                std::mem::take(&mut self.stub_edited_files),
                Arc::clone(&self.stubbed_count),
            )));
        }
    }

    fn after_analysis(&mut self, _compiler: &interface::Compiler, tcx: TyCtxt<'_>) -> Compilation {
        if self.log {
            LOGGED_SUMMARY.store(true, Ordering::Relaxed);
            let krate = tcx.crate_name(rustc_hir::def_id::LOCAL_CRATE);
            let skipped = SKIPPED_BORROWCK.load(Ordering::Relaxed);
            let stubbed = self.stubbed_count.load(Ordering::Relaxed);
            let ms = self.start.elapsed().as_millis();
            let cutoff_tag = if EARLY_CUTOFF_ACTIVE.load(Ordering::Relaxed) {
                "1"
            } else {
                "0"
            };
            eprintln!(
                "[nitro-driver] crate={krate} dep={} skipped_borrowck={skipped} stubbed_files={stubbed} early_cutoff={cutoff_tag} elapsed_ms={ms}",
                self.is_dep
            );
        }
        if self.items_only {
            Compilation::Stop
        } else {
            Compilation::Continue
        }
    }
}

fn main() -> std::process::ExitCode {
    let start = Instant::now();
    let mut args: Vec<String> = std::env::args().collect();

    if args.is_empty() {
        args.push("rustc".to_string());
    }

    let is_probe = args.iter().any(|a| {
        a == "-vV" || a == "-V" || a == "--version" || a == "--print" || a.starts_with("--print=")
    });

    let is_link_only = has_z_flag(&args, "link-only");
    let is_no_link = has_z_flag(&args, "no-link");

    let is_dep = !is_probe && is_dep_args(&args);
    IS_DEP_CRATE.store(is_dep, Ordering::Relaxed);

    let lazy = !is_probe && env_on("CARGO_NITRO_LAZY");
    let skip_dep_bck = lazy && is_dep && !env_on("CARGO_NITRO_STRICT_BORROWCK");
    SKIP_DEP_BORROWCK.store(skip_dep_bck, Ordering::Relaxed);

    let lazy_dev = lazy && !has_lto(&args) && is_debug_no_lto(&args) && !is_link_only;

    let hint_unused = !is_probe
        && !is_link_only
        && is_dep
        && (env_on("CARGO_NITRO_HINT_UNUSED") || (lazy_dev && !env_off("CARGO_NITRO_HINT_UNUSED")));
    if hint_unused && !has_flag(&args, "hint-mostly-unused") {
        args.push("-Zhint-mostly-unused".to_string());
    }

    if lazy_dev && !env_off("CARGO_NITRO_MIR_OPT0") && !has_flag(&args, "mir-opt-level") {
        args.push("-Zmir-opt-level=0".to_string());
    }

    if !is_probe
        && !is_link_only
        && env_on("CARGO_NITRO_CACHE_PROC_MACROS")
        && !has_flag(&args, "cache-proc-macros")
    {
        args.push("-Zcache-proc-macros=yes".to_string());
    }

    let force_opt0 = !is_probe && env_on("CARGO_NITRO_FORCE_OPT0") && !has_lto(&args);
    if force_opt0 {
        apply_force_opt0(&mut args, is_dep);
    }

    // Route non-LTO debug builds to Cranelift, keeping LLVM for any crate with global_asm!/naked_asm!.
    // During `-Z link-only`, there is no source `.rs` to scan, so skip `find_unsupported_cranelift_asm`.
    // During `-Z no-link`, Cranelift works normally.
    if !is_probe
        && env_on("CARGO_NITRO_CRANELIFT")
        && !has_lto(&args)
        && (is_debug_no_lto(&args) || force_opt0)
        && !has_flag(&args, "codegen-backend")
    {
        let strict_scan = std::env::var("CARGO_NITRO_STRICT_ASM_SCAN").as_deref() != Ok("0");
        if is_link_only {
            args.push("-Zcodegen-backend=cranelift".to_string());
        } else if let Some(hit) = find_unsupported_cranelift_asm(&args, strict_scan) {
            if env_on("CARGO_NITRO_LOG_LLVM") {
                eprintln!(
                    "[nitro-driver] LLVM_FALLBACK crate={} file={hit}",
                    find_crate_name(&args)
                );
            }
        } else {
            args.push("-Zcodegen-backend=cranelift".to_string());
        }
    }

    if !is_probe
        && !has_flag(&args, "-Zthreads")
        && let Ok(raw) = std::env::var("CARGO_NITRO_THREADS")
        && let Ok(n) = raw.trim().parse::<usize>()
        && n > 1
    {
        args.push(format!("-Zthreads={n}"));
    }

    let stub_check_enabled = !is_probe
        && !is_link_only
        && !is_no_link
        && env_on("CARGO_NITRO_STUB_CHECK")
        && !is_dep
        && is_metadata_only(&args);
    let stub_src_dir = if stub_check_enabled {
        args.iter()
            .find(|a| a.ends_with(".rs") && std::path::Path::new(a.as_str()).is_file())
            .and_then(|rs| {
                std::path::Path::new(rs.as_str())
                    .parent()
                    .map(PathBuf::from)
            })
    } else {
        None
    };
    let stub_since_nanos = std::env::var("CARGO_NITRO_CHECK_SINCE_NANOS")
        .ok()
        .and_then(|s| s.trim().parse::<u128>().ok());
    let stub_edited_files: HashSet<PathBuf> = std::env::var("CARGO_NITRO_EDITED_FILES")
        .unwrap_or_default()
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            let p = PathBuf::from(s);
            p.canonicalize().unwrap_or(p)
        })
        .collect();

    // Interface-only SVH early cutoff for debug workspace `rlib`/`lib` crates.
    let mut svh_sidecar: Option<PathBuf> = None;
    let try_early_cutoff = !is_probe
        && !is_link_only
        && !is_no_link
        && env_on("CARGO_NITRO_EARLY_CUTOFF")
        && !is_dep
        && !has_lto(&args)
        && is_debug_no_lto(&args)
        && is_rlib_only(&args)
        && !stub_check_enabled;
    if try_early_cutoff
        && let Some(out_dir) = find_flag_value(&args, "--out-dir")
        && let Some(crate_name) = find_flag_value(&args, "--crate-name")
        && let Some(svh) = early_cutoff::compute_interface_svh(&args)
    {
        OVERRIDE_SVH_LO.store(svh.0, Ordering::Relaxed);
        OVERRIDE_SVH_HI.store(svh.1, Ordering::Relaxed);
        EARLY_CUTOFF_ACTIVE.store(true, Ordering::Relaxed);
        let extra = args
            .iter()
            .find_map(|a| {
                a.strip_prefix("extra-filename=")
                    .or_else(|| a.strip_prefix("-Cextra-filename="))
            })
            .unwrap_or("");
        let sidecar_path = PathBuf::from(out_dir).join(format!("lib{crate_name}{extra}.nitro-svh"));
        // Write sidecar BEFORE running rustc so Cargo's pipelined downstream crates already see
        // `.nitro-svh` when they hash `--extern` inputs during a cold build. Remove it on failure.
        let _ = std::fs::create_dir_all(out_dir);
        let _ = std::fs::write(
            &sidecar_path,
            format!("{}\n", early_cutoff::format_svh_hex(svh)),
        );
        svh_sidecar = Some(sidecar_path);
    } else {
        EARLY_CUTOFF_ACTIVE.store(false, Ordering::Relaxed);
    }

    let stubbed_count = Arc::new(AtomicUsize::new(0));
    let log_enabled = !is_probe && env_on("CARGO_NITRO_LOG");
    let mut callbacks = NitroCallbacks {
        start,
        is_dep,
        hint_unused,
        items_only: !is_probe && env_on("CARGO_NITRO_ITEMS_ONLY"),
        log: log_enabled,
        stub_src_dir,
        stub_since_nanos,
        stub_edited_files,
        stubbed_count: Arc::clone(&stubbed_count),
    };

    let code = rustc_driver::catch_with_exit_code(|| {
        rustc_driver::compiler_entrypoint(&args, &mut callbacks);
    });
    if code != std::process::ExitCode::SUCCESS
        && let Some(sidecar_path) = svh_sidecar
    {
        let _ = std::fs::remove_file(sidecar_path);
    }
    if log_enabled && !LOGGED_SUMMARY.load(Ordering::Relaxed) {
        let krate = find_crate_name(&args);
        let skipped = SKIPPED_BORROWCK.load(Ordering::Relaxed);
        let stubbed = stubbed_count.load(Ordering::Relaxed);
        let ms = start.elapsed().as_millis();
        let cutoff_tag = if EARLY_CUTOFF_ACTIVE.load(Ordering::Relaxed) {
            "1"
        } else {
            "0"
        };
        eprintln!(
            "[nitro-driver] crate={krate} dep={is_dep} skipped_borrowck={skipped} stubbed_files={stubbed} early_cutoff={cutoff_tag} elapsed_ms={ms}"
        );
    }
    code
}
