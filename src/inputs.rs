//! Proof that the inputs of a compile did not change while the compiler was running.
//!
//! The source list of a crate is only known once rustc has written its `.d` file, so sources are
//! hashed *after* the compile. If one was edited meanwhile, the hash describes the new text while
//! the output was built from the old one. Storing that pair would hand out old code for the new
//! sources forever, so an entry is stored only when `InputGuard::verify` proves it cannot happen.
//!
//! The proof rests on the file *change time* (NTFS `ChangeTime`, Unix `ctime`), which moves on
//! every write and rename and, unlike the modification time, is not put back by tools that
//! restore timestamps. When in doubt the answer is "do not store": that only costs a later miss.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::cas;
use crate::hash::Hasher;

const NANOS_PER_SEC: i128 = 1_000_000_000;
/// File systems stamp with the timer tick (up to 16 ms), so a write can look slightly older.
const TICK_NANOS: i128 = 20_000_000;
/// A file stamped this shortly before it was hashed could change again without a new stamp.
const RACY_NANOS: i128 = 100_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stamp {
    len: u64,
    modified: i128,
    /// `None` when the file system keeps no change time (FAT, exFAT).
    changed: Option<i128>,
    /// Stamped by the clock of another machine, so not comparable with ours.
    remote: bool,
}

impl Stamp {
    /// Latest moment at which the file can have been touched, allowing for coarse stamps.
    fn latest_change(&self) -> Option<i128> {
        let changed = self.changed.filter(|_| !self.remote)?;
        let whole_seconds = changed % NANOS_PER_SEC == 0;
        Some(changed + if whole_seconds { NANOS_PER_SEC } else { 0 })
    }
}

struct KnownInput {
    path: PathBuf,
    stamp: Stamp,
    digest: [u8; 32],
}

/// Create it before reading any input, and ask `verify` after hashing the last one.
pub(crate) struct InputGuard {
    wall: i128,
    mono: Instant,
    known: Vec<KnownInput>,
}

fn wall_nanos() -> i128 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i128,
        Err(e) => -(e.duration().as_nanos() as i128),
    }
}

fn digest_file(path: &Path) -> io::Result<([u8; 32], u64)> {
    let mut h = Hasher::new();
    let len = h.update_file(path)?;
    Ok((h.finalize(), len))
}

fn path_key(path: &str) -> String {
    let norm = cas::normalize_lexical(path);
    if cfg!(windows) {
        norm.to_lowercase()
    } else {
        norm
    }
}

impl InputGuard {
    pub fn new() -> Self {
        InputGuard {
            wall: wall_nanos(),
            mono: Instant::now(),
            known: Vec::new(),
        }
    }

    /// Feed a file that is known before the compile (`--extern`, `OUT_DIR`) into the cache key
    /// and remember it, so that `verify` can compare it with its state after the compile.
    pub fn hash_known(&mut self, h: &mut Hasher, path: &Path) -> io::Result<()> {
        let stamp = stamp(path, true)?;
        let (digest, len) = digest_file(path)?;
        h.update(&digest);
        h.update(&len.to_le_bytes());
        self.known.push(KnownInput {
            path: path.to_path_buf(),
            stamp,
            digest,
        });
        Ok(())
    }

    /// `Ok` only if neither the known inputs nor `deps` (absolute paths, already hashed by the
    /// caller) changed since the guard was created. The error names what stands in the way.
    pub fn verify(&self, deps: &[String]) -> Result<(), String> {
        for k in &self.known {
            if !self.known_unchanged(k) {
                return Err(format!("{} changed", k.path.display()));
            }
        }
        let known: BTreeSet<String> = self
            .known
            .iter()
            .map(|k| path_key(&k.path.to_string_lossy()))
            .collect();
        let cwd = std::env::current_dir()
            .map(|d| path_key(&d.to_string_lossy()))
            .unwrap_or_default();
        let mut dirs = BTreeSet::new();
        for dep in deps {
            if known.contains(&path_key(dep)) {
                continue;
            }
            let path = Path::new(dep);
            self.untouched(path, true)?;
            if fs::symlink_metadata(path).map_or(true, |m| m.file_type().is_symlink()) {
                self.untouched(path, false)?;
            }
            collect_dirs(path, &cwd, &mut dirs);
        }
        // Renaming a directory leaves the stamps of the files in it alone.
        for dir in &dirs {
            self.untouched(dir, false)?;
        }
        // Stamps mean nothing if the clock was set back in between.
        let wall = wall_nanos() - self.wall;
        if wall + TICK_NANOS < self.mono.elapsed().as_nanos() as i128 {
            return Err("the system clock was set back".to_string());
        }
        Ok(())
    }

    fn untouched(&self, path: &Path, follow: bool) -> Result<(), String> {
        let name = path.display();
        let stamp = stamp(path, follow).map_err(|e| format!("{name}: {e}"))?;
        match stamp.latest_change() {
            None => Err(format!("{name} has no usable change time")),
            Some(t) if t >= self.wall - TICK_NANOS => Err(format!("{name} changed")),
            Some(_) => Ok(()),
        }
    }

    fn known_unchanged(&self, k: &KnownInput) -> bool {
        let Ok(now) = stamp(&k.path, true) else {
            return false;
        };
        if now.len != k.stamp.len || now.modified != k.stamp.modified {
            return false;
        }
        // Hard-linking an artifact into the cache moves its change time but not its content, and
        // parallel wrappers do that all the time: look at the content before giving up.
        let settled = now.changed == k.stamp.changed
            && k.stamp
                .latest_change()
                .is_some_and(|t| t < self.wall - RACY_NANOS);
        settled || digest_file(&k.path).is_ok_and(|(digest, _)| digest == k.digest)
    }
}

/// The directory of `file` and those above it up to (not including) `cwd`. The compiler runs in
/// `cwd`, which therefore cannot be swapped; outside of it only the direct parent is looked at.
fn collect_dirs(file: &Path, cwd: &str, dirs: &mut BTreeSet<PathBuf>) {
    let inside = format!("{}/", cwd.trim_end_matches('/'));
    let mut first = true;
    for dir in file.ancestors().skip(1) {
        let key = path_key(&dir.to_string_lossy());
        if key == cwd || dir.parent().is_none() || !(first || key.starts_with(&inside)) {
            break;
        }
        first = false;
        dirs.insert(dir.to_path_buf());
    }
}

#[cfg(windows)]
fn stamp(path: &Path, follow: bool) -> io::Result<Stamp> {
    use std::ffi::c_void;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;

    const FILE_READ_ATTRIBUTES: u32 = 0x80;
    const SHARE_ALL: u32 = 7;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_BASIC_INFO: i32 = 0;
    const FILE_REMOTE_PROTOCOL_INFO: i32 = 13;
    const REMOTE_PROTOCOL_INFO_SIZE: u32 = 116;
    /// 100 ns steps between 1601-01-01 and 1970-01-01.
    const UNIX_EPOCH_TICKS: i128 = 116_444_736_000_000_000;

    #[repr(C)]
    #[derive(Default)]
    struct FileBasicInfo {
        creation: i64,
        last_access: i64,
        last_write: i64,
        change: i64,
        attributes: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandleEx(
            file: *mut c_void,
            class: i32,
            info: *mut c_void,
            size: u32,
        ) -> i32;
    }

    let flags = FILE_FLAG_BACKUP_SEMANTICS
        | if follow {
            0
        } else {
            FILE_FLAG_OPEN_REPARSE_POINT
        };
    let file = fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(SHARE_ALL)
        .custom_flags(flags)
        .open(path)?;
    let mut basic = FileBasicInfo::default();
    // SAFETY: the handle is open for the whole call and the buffer is a live, writable
    // `FILE_BASIC_INFO` of exactly the size that is passed.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FILE_BASIC_INFO,
            (&raw mut basic).cast(),
            size_of::<FileBasicInfo>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // This query succeeds only for files on a network share.
    let mut remote = [0u32; REMOTE_PROTOCOL_INFO_SIZE as usize / 4];
    // SAFETY: as above, with a live buffer of `REMOTE_PROTOCOL_INFO_SIZE` bytes.
    let is_remote = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FILE_REMOTE_PROTOCOL_INFO,
            remote.as_mut_ptr().cast(),
            REMOTE_PROTOCOL_INFO_SIZE,
        )
    } != 0;
    let nanos = |ticks: i64| (i128::from(ticks) - UNIX_EPOCH_TICKS) * 100;
    Ok(Stamp {
        len: file.metadata()?.len(),
        modified: nanos(basic.last_write),
        changed: (basic.change > 0).then(|| nanos(basic.change)),
        remote: is_remote,
    })
}

#[cfg(unix)]
fn stamp(path: &Path, follow: bool) -> io::Result<Stamp> {
    use std::os::unix::fs::MetadataExt;
    let m = if follow {
        fs::metadata(path)?
    } else {
        fs::symlink_metadata(path)?
    };
    let nanos = |secs: i64, n: i64| i128::from(secs) * NANOS_PER_SEC + i128::from(n);
    Ok(Stamp {
        len: m.len(),
        modified: nanos(m.mtime(), m.mtime_nsec()),
        changed: Some(nanos(m.ctime(), m.ctime_nsec())),
        remote: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "cargo-nitro-inputs-{name}-{}-{}",
            std::process::id(),
            wall_nanos()
        ));
        fs::create_dir_all(d.join("src")).unwrap();
        d
    }

    fn settle() {
        std::thread::sleep(Duration::from_millis(150));
    }

    /// Write `a`, let it age, then report what the guard says after `change`.
    fn after(name: &str, change: impl Fn(&Path)) -> Result<(), String> {
        let root = temp(name);
        let file = root.join("src/a.rs");
        fs::write(&file, "one").unwrap();
        settle();
        let guard = InputGuard::new();
        change(&root);
        let res = guard.verify(&[file.to_string_lossy().into_owned()]);
        fs::remove_dir_all(&root).unwrap();
        res
    }

    #[test]
    fn quiet_sources_are_accepted_and_changes_refused() {
        assert_eq!(after("quiet", |_| {}), Ok(()));
        assert_eq!(
            after("read", |r| drop(fs::read(r.join("src/a.rs")).unwrap())),
            Ok(())
        );
        assert!(after("edit", |r| fs::write(r.join("src/a.rs"), "two").unwrap()).is_err());
        assert!(after("gone", |r| fs::remove_file(r.join("src/a.rs")).unwrap()).is_err());
        assert!(
            after("mtime", |r| {
                let f = r.join("src/a.rs");
                let old = fs::metadata(&f).unwrap().modified().unwrap();
                fs::write(&f, "two").unwrap();
                let open = fs::OpenOptions::new().write(true).open(&f).unwrap();
                open.set_modified(old).unwrap();
            })
            .is_err()
        );
        assert!(
            after("dir", |r| {
                fs::rename(r.join("src"), r.join("x")).unwrap();
                fs::rename(r.join("x"), r.join("src")).unwrap();
            })
            .is_err()
        );
    }

    #[test]
    fn known_inputs_survive_hard_links_but_not_edits() {
        let root = temp("known");
        let file = root.join("src/lib.rmeta");
        let hashed = || {
            fs::write(&file, "one").unwrap();
            settle();
            let mut g = InputGuard::new();
            g.hash_known(&mut Hasher::new(), &file).unwrap();
            g
        };
        let g = hashed();
        fs::hard_link(&file, root.join("link")).unwrap();
        assert_eq!(g.verify(&[]), Ok(()));
        fs::remove_file(root.join("link")).unwrap();

        let g = hashed();
        fs::write(&file, "two").unwrap();
        assert!(g.verify(&[]).is_err());

        let g = hashed();
        let old = fs::metadata(&file).unwrap().modified().unwrap();
        fs::write(&file, "two").unwrap();
        let open = fs::OpenOptions::new().write(true).open(&file).unwrap();
        open.set_modified(old).unwrap();
        assert!(g.verify(&[]).is_err(), "restored mtime");
        fs::remove_dir_all(&root).unwrap();
    }
}
