<a href="https://github.com/LunarWerxs/FerroJet/releases/latest"><img src="assets/readme.png" alt="FerroJet: drop-in Rust build accelerator" width="100%"></a>

# FerroJet

A drop-in Rust build accelerator: a zero-dependency SHA-256 build cache plus an optional Cranelift dev-build driver with automatic LLVM fallback.

**[Download](https://github.com/LunarWerxs/FerroJet/releases/latest)** · [Benchmarks](#-benchmarks) · [Quick Start](#-quick-start) · [How It Works](#%EF%B8%8F-how-it-works) · [FAQ](#-faq)

[![Release](https://img.shields.io/github/v/release/LunarWerxs/FerroJet?color=f97316)](https://github.com/LunarWerxs/FerroJet/releases) [![CI](https://github.com/LunarWerxs/FerroJet/actions/workflows/ci.yml/badge.svg)](https://github.com/LunarWerxs/FerroJet/actions/workflows/ci.yml) [![Stars](https://img.shields.io/github/stars/LunarWerxs/FerroJet?color=f6b02e)](https://github.com/LunarWerxs/FerroJet/stargazers) [![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE) [![Discord](https://img.shields.io/badge/Discord-join_the_community-5865F2?logo=discord&logoColor=white)](https://discord.gg/PsWpeNUzhk)

```bash
cargo ferrojet build                 # fast dev build + SHA-256 cache + C/C++ cache
cargo ferrojet build --fast-release  # tiered release build (hot ThinLTO + lld cache, cold deps -Os)
cargo ferrojet check                 # fast check with sibling body stubbing
cargo ferrojet test                  # cached & accelerated test runs
```

## TL;DR

- **Up to 25.6× faster clean-target rebuilds.** Full SHA-256 caching across libraries, binaries, DLLs, proc-macros, and build scripts—where stock Cargo starts at **0%**.
- **2×–4.8× faster from-scratch dev builds.** Optional `ferrojet-driver` turns on Cranelift, multi-threaded compilation, and unoptimized dependencies automatically.
- **Doesn't crash on real-world crates.** Scans each crate for `global_asm!` / `naked_asm!` and falls back to LLVM only for that crate.
- **4 GiB automatic LRU disk cap.** Hard-links outputs on the same drive so your cache never doubles disk usage or grows forever.
- **Zero config, zero dependencies, release-safe.** `--release` always stays on stock stable Rust. MIT licensed.

## ⚡ Benchmarks

<img src="assets/benchmarks.svg" alt="FerroJet end-to-end build time comparison chart" width="100%">

Real end-to-end stopwatch timings measured on standard 4-core Windows and Linux runners with a clean `target/` directory:

| Project | Stock Cargo (`0%` hit) | FerroJet Cold (`0%` hit) | FerroJet Warm (clean target) | Clean-Target Hit Rate (Stock → FerroJet) |
| --- | ---: | ---: | ---: | ---: |
| 174-crate Windows desktop app | 161.80s | **33.98s (4.76×)** | 39.76s (4.07×)* | `0% → 98.9%` |
| 349-crate Windows desktop app | ~273.7s | **97.82s (2.80×)** | **10.69s (25.6×)** | `0% → 99.7%` |
| 109-crate Linux workspace | 57.33s | **27.36s (2.10×)** | **2.39s (12.5×)** | `0% → 100%` |

<sub>*Stock Cargo only reuses artifacts inside the same `target/` folder—on a clean `target/`, new branch checkout, or CI run its cache hit rate is **0%**. The 174-crate app re-runs C `build.rs` scripts when `target/` is completely empty.</sub>

## ✨ At a glance

| Capability | Stock Cargo | `sccache` | FerroJet |
| --- | :---: | :---: | :---: |
| Shared cache across clean targets / branches / repos | No (`0%`) | Partial | **Yes (`~99%`)** |
| Caches binaries, DLLs & proc-macros | No | Skipped | **Yes** |
| Built-in disk size cap | No | Manual | **4 GiB auto-LRU + hard-links** |
| Faster zero-cache cold dev builds | No | No | **2×–4.8× (Cranelift + dep skip)** |
| Handles crates with `global_asm!` / `naked_asm!` | Yes | N/A | **Yes (auto per-crate LLVM fallback)** |
| External dependencies | N/A | Many | **Zero (pure Rust `std`)** |
| `--release` builds stay stock stable Rust | Yes | Yes | **Yes** |

## 📦 Install

### Prebuilt binaries (recommended)

Includes both `cargo-ferrojet` and the optional `ferrojet-driver`. Drop both files anywhere on your `PATH`.

| Platform | Archive |
| --- | --- |
| **Windows (x64)** | **[`ferrojet-v0.1.0-x86_64-pc-windows-msvc.zip`](https://github.com/LunarWerxs/FerroJet/releases/download/v0.1.0/ferrojet-v0.1.0-x86_64-pc-windows-msvc.zip)** |
| **Linux (x64)** | **[`ferrojet-v0.1.0-x86_64-unknown-linux-gnu.tar.gz`](https://github.com/LunarWerxs/FerroJet/releases/download/v0.1.0/ferrojet-v0.1.0-x86_64-unknown-linux-gnu.tar.gz)** |
| **Checksums** | [`SHA256SUMS.txt`](https://github.com/LunarWerxs/FerroJet/releases/download/v0.1.0/SHA256SUMS.txt) |

### Build from source

```bash
# Cache CLI only (zero dependencies, stable Rust)
cargo install --git https://github.com/LunarWerxs/FerroJet

# Optional: build ferrojet-driver for 2×–4.8× faster cold dev builds
rustup toolchain install nightly-2026-12-21 --component rustc-dev rustc-codegen-cranelift-preview llvm-tools
cargo +nightly-2026-12-21 build --release --manifest-path driver/Cargo.toml
```

Place `ferrojet-driver` (or `ferrojet-driver.exe`) right next to `cargo-ferrojet` or anywhere on your `PATH` and it will be detected automatically.

## 🚀 Quick Start

```bash
cargo ferrojet build      # build with cache (+ fast cold dev mode when driver is installed)
cargo ferrojet test       # test with cache (+ fast cold dev mode when driver is installed)
cargo ferrojet check      # check with cache
cargo ferrojet status     # inspect cache size, cap, driver, and toolchain
```

To enable the build cache for **every** plain `cargo` command on your machine, add this to `~/.cargo/config.toml` (or `%USERPROFILE%\.cargo\config.toml` on Windows):

```toml
[build]
rustc-wrapper = "cargo-ferrojet"
```

Pass `--stable` or `--release` (or set `FERROJET_DEFAULT_STABLE=1`) to run stock stable Rust at any time.

## ⚙️ How It Works

- **Full SHA-256 build cache (`cargo-ferrojet`)**: Hashes compiler version, normalized flags, relevant env vars, `--extern` inputs, `OUT_DIR` files, and every file listed in `.d` depfiles—so editing an `include_str!` asset or a single interior byte invalidates the entry reliably. Outputs are hard-linked on the same drive and capped at 4 GiB with automatic LRU pruning.
- **Smart dev compiler driver (`ferrojet-driver`)**: Routes unoptimized dev builds to Cranelift (`-Zcodegen-backend=cranelift`), scans each crate's `src/` and `OUT_DIR` to fall back to LLVM only when `global_asm!` or `naked_asm!` is present, skips redundant `mir_borrowck` on already-verified third-party crates while always checking your own workspace code, and turns on `-Zthreads=N` automatically.
- **Release safety**: `--release` always bypasses nightly, Cranelift, and borrowck skipping and compiles with stock stable Rust.

## Reference

<details>
<summary><strong>All commands &amp; flags</strong></summary>

<br/>

| Command | Purpose |
| --- | --- |
| `cargo ferrojet build [flags] [cargo args...]` | Build with cache (+ fast cold dev mode when driver is installed) |
| `cargo ferrojet build --fast-release [cargo args...]` | Tiered release build: hot workspace crates use `linker-plugin-lto` + `lld` ThinLTO cache; cold deps use `-Os` + `embed-bitcode=no` (stable Rust) |
| `cargo ferrojet test [flags] [cargo args...]` | Test with cache (+ fast cold dev mode when driver is installed) |
| `cargo ferrojet check [flags] [cargo args...]` | Check with cache + sibling concrete body stubbing (when driver is installed) |
| `cargo ferrojet run [flags] [cargo args...]` | Build and run with cache |
| `cargo ferrojet clippy [cargo args...]` | Run Clippy (`clippy-driver` passes through cleanly) |
| `cargo ferrojet status` | Show Rust CAS, C/C++ CAS, ThinLTO cache size, cap, driver, and detected nightly toolchain |
| `cargo ferrojet cache-prune` | Enforce the configured disk cap immediately (across Rust and C/C++ CAS) |
| `cargo ferrojet cache-clear` | Delete all cached entries (Rust CAS, C/C++ CAS, and ThinLTO cache) |

Flags: `--stable`, `--fast-cold`, `--fast-release`, `--lazy`, `--cranelift`, `--no-cc-cache`, `--driver <PATH>`, `--windows-trimmed <PATH>`.

</details>

<details>
<summary><strong>Environment variables</strong></summary>

<br/>

| Variable | Default | Meaning |
| --- | --- | --- |
| `FERROJET_CAS_DIR` | `%LOCALAPPDATA%\ferrojet\cas` / `~/.cache/ferrojet` | Override cache directory (on Windows, uses `<DRIVE>:\.ferrojet-cas` when `target/` is on another drive so hard-links work) |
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
| `FERROJET_FAST_RELEASE` | `0` | Set to `1` to enable tiered `--fast-release` (hot ThinLTO + `lld` cache, cold deps `-Os` no-LTO) |
| `FERROJET_HOT_CRATES` | unset | Comma-separated third-party crate names to promote into the hot ThinLTO tier |
| `FERROJET_COLD_OPT` | `s` | Optimization level for cold third-party deps under `--fast-release` (`0\|1\|2\|3\|s\|z`) |
| `FERROJET_LTO_O0` | `0` | Set to `1` to pass `/opt:lldlto=0` / `--lto-O0` when linking helper binaries under `--fast-release` |
| `FERROJET_CC_CACHE` | `1` | Set to `0` to disable automatic C/C++ `build.rs` (`cc-rs`) caching |
| `FERROJET_EARLY_CUTOFF` | `1` (driver) | Set to `0` to disable interface-only SVH early cutoff on debug workspace `rlib` crates |
| `FERROJET_STUB_CHECK` | `1` (driver) | Set to `0` to disable sibling concrete body stubbing during `cargo ferrojet check` |
| `FERROJET_STATS_FILE` | unset | Append `HIT`/`MISS`/`CC-HIT`/`CC-MISS <name>` lines to a file |
| `FERROJET_WINDOWS_TRIMMED` | unset | Optional path to a trimmed `windows 0.62.2` crate directory |

</details>

## FAQ

<details>
<summary><strong>Is it safe for shipping production binaries?</strong></summary>

Yes. `--release` always bypasses nightly, Cranelift, and dependency borrowck skipping and compiles with stock stable Rust.

</details>

<details>
<summary><strong>Will the cache eat my hard drive?</strong></summary>

No. It hard-links outputs on the same volume so you don't pay twice for disk space, and automatically evicts least-recently-used entries down to 85% once it reaches **4 GiB** (`FERROJET_MAX_GB` to change it).

</details>

<details>
<summary><strong>What if one of my dependencies uses raw assembly?</strong></summary>

`ferrojet-driver` scans each crate's `src/` and `OUT_DIR` for `global_asm!` and `naked_asm!` (ignoring comments and non-x86_64 arch files) and keeps LLVM for only that crate while the rest of your build stays on Cranelift.

</details>

<details>
<summary><strong>Do I need nightly Rust to use FerroJet?</strong></summary>

No. `cargo-ferrojet` works out of the box on stable Rust as a full SHA-256 build cache. Nightly is only needed if you also want `ferrojet-driver` for faster zero-cache cold dev builds.

</details>

## 📄 License

[MIT](LICENSE) © [LunarWerx](https://github.com/LunarWerxs)

Made by [LunarWerx Studios](https://lunarwerx.com).

<div align="center">
<br/>
<img src="assets/ferrojet-icon.png" alt="FerroJet" width="48">
<br/>
<sub><strong>FerroJet</strong>: stop waiting on rustc.</sub>
</div>
