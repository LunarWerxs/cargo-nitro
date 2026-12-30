//! `StubbingFileLoader` for `cargo ferrojet check`.
//! Reads unchanged sibling `.rs` files from disk and strips their concrete function bodies
//! to `{ loop {} }` (preserving line counts) so `rustc` skips redundant body typeck/borrowck.
//! Fails closed to verbatim file contents on any hazard or error.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::UNIX_EPOCH;

use rustc_span::source_map::{FileLoader, RealFileLoader};

use crate::early_cutoff;

pub struct StubbingFileLoader {
    real: RealFileLoader,
    crate_src_dir: PathBuf,
    since_nanos: Option<u128>,
    edited_files: HashSet<PathBuf>,
    stubbed_count: Arc<AtomicUsize>,
}

impl StubbingFileLoader {
    pub fn new(
        crate_src_dir: PathBuf,
        since_nanos: Option<u128>,
        edited_files: HashSet<PathBuf>,
        stubbed_count: Arc<AtomicUsize>,
    ) -> Self {
        Self {
            real: RealFileLoader,
            crate_src_dir: crate_src_dir.canonicalize().unwrap_or(crate_src_dir),
            since_nanos,
            edited_files,
            stubbed_count,
        }
    }

    fn should_stub(&self, path: &Path) -> bool {
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            return false;
        }
        let canon = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        if !canon.starts_with(&self.crate_src_dir) {
            return false;
        }
        if self.edited_files.contains(&canon) || self.edited_files.contains(path) {
            return false;
        }
        if let Some(since) = self.since_nanos {
            let Ok(meta) = fs::metadata(&canon) else {
                return false;
            };
            let Ok(mtime) = meta.modified() else {
                return false;
            };
            let Ok(dur) = mtime.duration_since(UNIX_EPOCH) else {
                return false;
            };
            // File was modified at or after the last successful check -> read verbatim!
            if dur.as_nanos() >= since {
                return false;
            }
            return true;
        }
        // Without a cutoff timestamp, only stub if an explicit edited-file allowlist was supplied.
        !self.edited_files.is_empty()
    }
}

impl FileLoader for StubbingFileLoader {
    fn file_exists(&self, path: &Path) -> bool {
        self.real.file_exists(path)
    }

    fn read_file(&self, path: &Path) -> io::Result<String> {
        let raw = self.real.read_file(path)?;
        if !self.should_stub(path) {
            return Ok(raw);
        }
        match early_cutoff::strip_concrete_bodies(&raw, true) {
            Ok(stubbed) if stubbed != raw => {
                self.stubbed_count.fetch_add(1, Ordering::Relaxed);
                Ok(stubbed)
            }
            _ => Ok(raw),
        }
    }

    fn read_binary_file(&self, path: &Path) -> io::Result<Arc<[u8]>> {
        self.real.read_binary_file(path)
    }

    fn current_directory(&self) -> io::Result<PathBuf> {
        self.real.current_directory()
    }
}
