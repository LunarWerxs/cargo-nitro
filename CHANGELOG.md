# Changelog

All notable changes to Cargo Nitro are documented in this file.

## [0.3.1] - 2026-12-31

### Fixed
- **Link-only builds in a second target folder**: a cached binary was linked against the object files of the folder that first built it. The link failed, printed an error and fell back to a normal build. Such an entry is now used only for the folder that made it.

## [0.3.0] - 2026-12-31

FerroJet is now **Cargo Nitro**: `cargo-nitro`, `nitro-driver`, and `CARGO_NITRO_*` instead of `FERROJET_*`.

### Fixed
- **Old code served for new sources**: a source edited while the compiler was running had the old output stored under its new content, and every later build got that old output. An entry is now stored only when the file change times prove that no input changed during the compile. This covers the Rust, link-only and C/C++ caches, edits that restore the modification time, renamed folders and deleted files.
- Entries written by earlier versions are never used again.

### Added
- **`cargo nitro update`** and **`cargo nitro auto-update on`**: install the latest release, verified by checksum, without ever getting in the way of a running build.
- **`--fast-release`**, a C/C++ compile cache, early cutoff for body-only edits, and a link-only path for binaries.

## [0.2.0] - 2026-12-30

### Added
- **`@response` file expansion**: expands compiler `@file` response arguments cleanly so large invocations keep accurate cache keys.
- **Environment variable dependency tracking**: tracks environment variables that affect compilation so cache hits stay sound.
- **`CACHEDIR.TAG` marker**: marks the Cargo Nitro cache directory with the standard `CACHEDIR.TAG` so backup and indexing tools skip it automatically.

### Improved
- **Hardened CAS & streaming wrapper**: improved cache integrity handling, fast linker injection, and streaming stdout/stderr pass-through.
- **Throttled LRU touch**: reduces filesystem metadata writes on repeated cache hits.

## [0.1.0] - 2026-12-29

### Added
- **Zero-dependency SHA-256 build cache (`cargo-nitro`)**: caches every crate type (`rlib`, `bin`, `cdylib`, `dylib`, `proc-macro`, `build-script`) using full content hashes, hard-links outputs to avoid duplicating files on disk, supports Cargo pipelining and Cargo 1.100+ build layouts, and handles incremental builds and `clippy-driver`/`rustdoc`/`miri` passthrough.
- **Automatic 4 GiB LRU cache cap**: tracks last-used timestamps on hits and writes, prunes oldest entries down to 85% automatically, and adds `cargo nitro status`, `cargo nitro cache-prune`, and `cargo nitro cache-clear`.
- **Optional fast dev compiler driver (`nitro-driver`)**: enables Cranelift for unoptimized dev builds with automatic per-crate LLVM fallback when `global_asm!` or `naked_asm!` is detected, skips redundant borrow-checking on already-verified third-party dependencies while always checking workspace code and preserving consts/statics/opaque return types, and supports parallel frontend threads (`-Zthreads=N`).
- **Release safety**: `--release` builds always use stock stable Rust with full optimization and borrow checking.
- **Prebuilt binaries** for Windows (`x86_64-pc-windows-msvc`) and Linux (`x86_64-unknown-linux-gnu`) with SHA-256 checksums.
