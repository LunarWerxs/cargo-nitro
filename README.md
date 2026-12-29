# FerroJet

Drop-in Rust build accelerator: a zero-dependency SHA-256 build cache plus an optional Cranelift dev-build driver with automatic LLVM fallback.

[![CI](https://github.com/LunarWerxs/FerroJet/actions/workflows/ci.yml/badge.svg)](https://github.com/LunarWerxs/FerroJet/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Releases](https://img.shields.io/github/v/release/LunarWerxs/FerroJet)](https://github.com/LunarWerxs/FerroJet/releases)

## What you get

- **A build cache that actually caches your build.** Replaces `sccache`-style gaps with full SHA-256 content hashing across libraries, binaries, DLLs, proc-macros, and build scripts—with hard-links so it does not double disk usage and an automatic **4 GiB LRU disk cap**.
- **Faster from-scratch dev builds that don't crash on real apps.** When `ferrojet-driver` and nightly are installed, dev builds automatically use Cranelift, multi-threaded compilation, and unoptimized third-party dependencies—and automatically fall back to LLVM only for the rare crate that uses `global_asm!` or `naked_asm!`.
- **Zero-config drop-in.** Works on stable Rust right away with no edits to your `Cargo.toml`. `--release` builds always stay on standard stable Rust.

## Benchmarks

Real end-to-end stopwatch timings measured on standard 4-core Windows and Linux runners:

| Project | Baseline (stock Cargo) | From-scratch dev (`ferrojet-driver`) | Clean-target warm rebuild (`cargo-ferrojet`) | Cache hit rate |
| --- | ---: | ---: | ---: | ---: |
| 174-crate Windows desktop app | 161.80s | **33.98s (4.76×)** | 39.76s (4.07×) | 98.9% |
| 349-crate Windows desktop app | ~273.7s | **97.82s (2.80×)** | **10.69s (25.6×)** | 99.7% |
| 109-crate Linux workspace | 57.33s | **27.36s (2.10×)** | **2.39s (12.5×)** | 100% |

*Rebuilds on the 174-crate app re-run its C `build.rs` scripts on a completely empty target directory. Inside a single target directory or with Cargo pipelining, hits are near-instant.*

## Quick Start

### 1. Install

**Prebuilt binaries (recommended — includes both `cargo-ferrojet` and `ferrojet-driver`):**
Download the latest archive for Windows or Linux from [GitHub Releases](https://github.com/LunarWerxs/FerroJet/releases) and place both binaries on your `PATH`.

**Or build from source (cache CLI only, zero dependencies, stable Rust):**
```bash
cargo install --git https://github.com/LunarWerxs/FerroJet
```

### 2. Run it

```bash
cargo ferrojet build
cargo ferrojet test
cargo ferrojet check
cargo ferrojet status
```

To use the cache automatically for every plain `cargo` command on your machine, add this to `~/.cargo/config.toml` (or `%USERPROFILE%\.cargo\config.toml` on Windows):

```toml
[build]
rustc-wrapper = "cargo-ferrojet"
```

### 3. Optional: unlock 2×–5× faster from-scratch dev builds

If you built from source and want the optional Cranelift + dependency borrowck-skip driver:

```bash
rustup toolchain install nightly-2026-12-21 --component rustc-dev rustc-codegen-cranelift-preview llvm-tools
cargo +nightly-2026-12-21 build --release --manifest-path driver/Cargo.toml
```

Place `ferrojet-driver` (or `ferrojet-driver.exe`) right next to `cargo-ferrojet` (or anywhere on `PATH`). `cargo ferrojet build` and `cargo ferrojet test` detect it automatically.

Pass `--stable` or `--release` (or set `FERROJET_DEFAULT_STABLE=1`) to run stock stable Rust at any time.

## How it works

1. **Full SHA-256 content-addressed cache (`cargo-ferrojet`)**: Hashes compiler version, normalized flags, relevant environment variables, `--extern` inputs, `OUT_DIR` files, and every input listed in `.d` depfiles (so editing an `include_str!` asset or a single interior byte invalidates the cache reliably). Outputs are hard-linked on the same drive and capped at 4 GiB with automatic LRU pruning.
2. **Smart dev compiler driver (`ferrojet-driver`)**:
   - Switches non-LTO dev builds to Cranelift (`-Zcodegen-backend=cranelift`) and scans each crate's `src/` and `OUT_DIR` to fall back to LLVM only if `global_asm!` or `naked_asm!` is used.
   - Skips redundant `mir_borrowck` on already-verified third-party dependencies (`--cap-lints allow`), while always running full borrow checking on your own workspace crates and preserving const/static evaluation and opaque return types (`async fn` / `impl Trait`).
   - Runs `-Zthreads=N` automatically for faster frontend work.
   - On Windows, sets `CFLAGS_x86_64_pc_windows_msvc=/Od` for dev builds unless you override it.
3. **Never compromises release builds**: `--release` always bypasses nightly, Cranelift, and borrowck skipping and compiles with stock stable Rust.

## Commands

| Command | Purpose |
| --- | --- |
| `cargo ferrojet build [flags] [cargo args...]` | Build with cache (+ fast cold dev mode when driver is installed) |
| `cargo ferrojet test [flags] [cargo args...]` | Test with cache (+ fast cold dev mode when driver is installed) |
| `cargo ferrojet check [flags] [cargo args...]` | Check with cache |
| `cargo ferrojet run [flags] [cargo args...]` | Build and run with cache |
| `cargo ferrojet clippy [cargo args...]` | Run Clippy (passes `clippy-driver` through cleanly) |
| `cargo ferrojet status` | Show cache path, size, cap, driver, and detected nightly toolchain |
| `cargo ferrojet cache-prune` | Enforce the configured disk cap immediately |
| `cargo ferrojet cache-clear` | Delete all cached entries |

Useful flags: `--stable`, `--fast-cold`, `--lazy`, `--cranelift`, `--driver <PATH>`, `--windows-trimmed <PATH>`.

## Environment variables

| Variable | Default | Meaning |
| --- | --- | --- |
| `FERROJET_CAS_DIR` | `%LOCALAPPDATA%\ferrojet\cas` / `~/.cache/ferrojet` | Override cache directory (on Windows, uses `<DRIVE>:\.ferrojet-cas` automatically if `target/` is on another drive so hard-links work) |
| `FERROJET_MAX_GB` | `4` | Cache size cap in GiB (minimum `0.0625`; `0` disables eviction) |
| `FERROJET_MAX_BYTES` | unset | Exact cache size cap in bytes (overrides `FERROJET_MAX_GB`) |
| `FERROJET_DISABLE` | `0` | Set to `1` to bypass the cache wrapper |
| `FERROJET_DEFAULT_STABLE` | `0` | Set to `1` to stay on stable Rust unless `--fast-cold` / `--cranelift` / `--lazy` is passed |
| `FERROJET_DRIVER` | auto | Path to `ferrojet-driver` |
| `FERROJET_TOOLCHAIN` | `nightly-2026-12-21` | Override nightly toolchain for `ferrojet-driver` |
| `FERROJET_THREADS` | `clamp(cpus/4, 4, 8)` | Set `-Zthreads=N` |
| `FERROJET_STRICT_BORROWCK` | `0` | Set to `1` to keep borrow checking on third-party dependencies |
| `FERROJET_LOG` | `0` | Set to `1` to print cache `HIT`/`MISS` and driver timings to stderr |
| `FERROJET_LOG_LLVM` | `0` | Set to `1` to log which crates fell back from Cranelift to LLVM |
| `FERROJET_STATS_FILE` | unset | Append `HIT`/`MISS <crate>` lines to a file |
| `FERROJET_WINDOWS_TRIMMED` | unset | Optional path to a trimmed `windows 0.62.2` crate directory |

## License

[MIT](LICENSE) © 2026 LunarWerx
