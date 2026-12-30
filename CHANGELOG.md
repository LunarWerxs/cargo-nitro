# Changelog

All notable changes to FerroJet are documented in this file.

## [0.2.0] - 2026-12-30

### Added
- **`@response` file expansion**: expands compiler `@file` response arguments cleanly so large invocations keep accurate cache keys.
- **Environment variable dependency tracking**: tracks environment variables that affect compilation so cache hits stay sound.
- **`CACHEDIR.TAG` marker**: marks the FerroJet cache directory with the standard `CACHEDIR.TAG` so backup and indexing tools skip it automatically.

### Improved
- **Hardened CAS & streaming wrapper**: improved cache integrity handling, fast linker injection, and streaming stdout/stderr pass-through.
- **Throttled LRU touch**: reduces filesystem metadata writes on repeated cache hits.

## [0.1.0] - 2026-12-29

### Added
- **Zero-dependency SHA-256 build cache (`cargo-ferrojet`)**: caches every crate type (`rlib`, `bin`, `cdylib`, `dylib`, `proc-macro`, `build-script`) using full content hashes, hard-links outputs to avoid duplicating files on disk, supports Cargo pipelining and Cargo 1.100+ build layouts, and handles incremental builds and `clippy-driver`/`rustdoc`/`miri` passthrough.
- **Automatic 4 GiB LRU cache cap**: tracks last-used timestamps on hits and writes, prunes oldest entries down to 85% automatically, and adds `cargo ferrojet status`, `cargo ferrojet cache-prune`, and `cargo ferrojet cache-clear`.
- **Optional fast dev compiler driver (`ferrojet-driver`)**: enables Cranelift for unoptimized dev builds with automatic per-crate LLVM fallback when `global_asm!` or `naked_asm!` is detected, skips redundant borrow-checking on already-verified third-party dependencies while always checking workspace code and preserving consts/statics/opaque return types, and supports parallel frontend threads (`-Zthreads=N`).
- **Release safety**: `--release` builds always use stock stable Rust with full optimization and borrow checking.
- **Prebuilt binaries** for Windows (`x86_64-pc-windows-msvc`) and Linux (`x86_64-unknown-linux-gnu`) with SHA-256 checksums.
