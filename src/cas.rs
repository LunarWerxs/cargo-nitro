//! Sound content-addressed store (CAS) with same-volume hard-links
//! (and atomic copy fallback across volumes) plus automatic LRU disk cap.
//!
//! Layout under `<cas_dir>`:
//!   entries/<p2>/<primary_key>/<dep_sig>/
//!     manifest.tsv   (norm_key \t sha256 \t size \t is_depfile)
//!     deps.txt       (sorted list of input file paths recorded from .d)
//!     stdout.bin
//!     stderr.bin
//!     .last_used
//!     art/<idx>      (hard-linked artifact bytes)

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::hash::{self, Hasher};

/// Default maximum disk size for the Cargo Nitro CAS cache: 4 GiB.
pub const DEFAULT_MAX_CACHE_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// Minimum non-zero cap allowed via `CARGO_NITRO_MAX_GB` (64 MiB).
const MIN_MAX_CACHE_BYTES: u64 = 64 * 1024 * 1024;
/// Minimum interval between automatic opportunistic prunes during `store_entry`.
const AUTO_PRUNE_INTERVAL_SECS: u64 = 60;
/// Avoid rewriting `.last_used` on every CAS hit within this window.
const LAST_USED_TOUCH_INTERVAL_SECS: u64 = 300;
/// Reap abandoned `.tmp-*` staging directories older than this age during pruning.
const STALE_TMP_AGE_SECS: u64 = 60 * 60;
const SECS_PER_DAY: u64 = 24 * 60 * 60;
const WIN_LONG_PATH_THRESHOLD: usize = 240;
const CACHEDIR_TAG_CONTENT: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by cargo-nitro.\n";

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Returns the configured maximum cache size in bytes.
/// Checks `CARGO_NITRO_MAX_BYTES` first, then `CARGO_NITRO_MAX_GB` (float GiB, floor 64 MiB).
/// Explicit `0` disables automatic eviction. Defaults to 4 GiB.
pub fn max_cache_bytes() -> u64 {
    if let Ok(raw) = std::env::var("CARGO_NITRO_MAX_BYTES")
        && let Ok(val) = raw.trim().parse::<u64>()
    {
        return val;
    }
    if let Ok(raw) = std::env::var("CARGO_NITRO_MAX_GB")
        && let Ok(gb) = raw.trim().parse::<f64>()
        && gb.is_finite()
        && gb >= 0.0
    {
        if gb == 0.0 {
            return 0;
        }
        let bytes = (gb * (1024.0 * 1024.0 * 1024.0)) as u64;
        return bytes.max(MIN_MAX_CACHE_BYTES);
    }
    DEFAULT_MAX_CACHE_BYTES
}

/// Returns the optional maximum entry age in seconds from `CARGO_NITRO_MAX_AGE_DAYS`.
/// `0` or unset disables age-based eviction.
pub fn max_cache_age_secs() -> Option<u64> {
    let raw = std::env::var("CARGO_NITRO_MAX_AGE_DAYS").ok()?;
    let days = raw.trim().parse::<u64>().ok()?;
    if days == 0 {
        None
    } else {
        Some(days.saturating_mul(SECS_PER_DAY))
    }
}

/// Strip a Windows `\\?\` (or `//?/`) verbatim drive prefix while leaving `\\?\UNC\...` intact.
pub fn strip_windows_verbatim(s: &str) -> &str {
    let rest = s.strip_prefix(r"\\?\").or_else(|| s.strip_prefix("//?/"));
    let Some(rest) = rest else {
        return s;
    };
    if rest.len() >= 4
        && (rest[..4].eq_ignore_ascii_case(r"UNC\") || rest[..4].eq_ignore_ascii_case("UNC/"))
    {
        return s;
    }
    let b = rest.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        rest
    } else {
        s
    }
}

fn with_windows_long_path(p: &Path) -> PathBuf {
    if !cfg!(windows) {
        return p.to_path_buf();
    }
    let s = p.to_string_lossy();
    if s.len() < WIN_LONG_PATH_THRESHOLD || s.starts_with(r"\\?\") || s.starts_with(r"\\.\") {
        return p.to_path_buf();
    }
    let back = s.replace('/', "\\");
    if let Some(unc) = back.strip_prefix(r"\\") {
        return PathBuf::from(format!(r"\\?\UNC\{unc}"));
    }
    let b = back.as_bytes();
    if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\' {
        return PathBuf::from(format!(r"\\?\{back}"));
    }
    p.to_path_buf()
}

/// Purely lexical path normalization with zero filesystem I/O:
/// strips Windows verbatim drive prefixes (preserving `\\?\UNC\`), normalizes separators to `/`,
/// uppercases ASCII drive letters, and collapses `.` and `..` components.
pub fn normalize_lexical(p: &str) -> String {
    let stripped = strip_windows_verbatim(p).replace('\\', "/");
    let (prefix, is_abs, body) = if let Some(rest) = stripped.strip_prefix("//?/UNC/") {
        ("//?/UNC/".to_string(), true, rest)
    } else if let Some(rest) = stripped.strip_prefix("//?/unc/") {
        ("//?/UNC/".to_string(), true, rest)
    } else if let Some(rest) = stripped.strip_prefix("//") {
        ("//".to_string(), true, rest)
    } else if stripped.len() >= 2
        && stripped.as_bytes()[0].is_ascii_alphabetic()
        && stripped.as_bytes()[1] == b':'
    {
        let drive = (stripped.as_bytes()[0] as char).to_ascii_uppercase();
        let after = &stripped[2..];
        if let Some(rest) = after.strip_prefix('/') {
            (format!("{drive}:/"), true, rest)
        } else {
            (format!("{drive}:"), false, after)
        }
    } else if let Some(rest) = stripped.strip_prefix('/') {
        ("/".to_string(), true, rest)
    } else {
        (String::new(), false, stripped.as_str())
    };

    let mut stack: Vec<&str> = Vec::new();
    for seg in body.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if let Some(last) = stack.last()
                    && *last != ".."
                {
                    stack.pop();
                } else if !is_abs {
                    stack.push("..");
                }
            }
            other => stack.push(other),
        }
    }

    if stack.is_empty() {
        if prefix.is_empty() {
            ".".to_string()
        } else {
            prefix
        }
    } else {
        format!("{prefix}{}", stack.join("/"))
    }
}

fn read_last_used_secs(entry_dir: &Path) -> u64 {
    let marker = entry_dir.join(".last_used");
    if let Ok(s) = fs::read_to_string(&marker)
        && let Ok(ts) = s.trim().parse::<u64>()
    {
        return ts;
    }
    fs::metadata(entry_dir)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn touch_last_used(entry_dir: &Path) {
    let now = now_unix_secs();
    if now.saturating_sub(read_last_used_secs(entry_dir)) < LAST_USED_TOUCH_INTERVAL_SECS {
        return;
    }
    let _ = fs::write(entry_dir.join(".last_used"), format!("{now}\n"));
}

fn ensure_cachedir_tag(cas_dir: &Path) {
    let tag = cas_dir.join("CACHEDIR.TAG");
    if !tag.exists() {
        let _ = fs::write(tag, CACHEDIR_TAG_CONTENT);
    }
}

fn env_deps_match(
    env_deps: &[(String, Option<String>)],
    target_root: &Path,
    out_dir: &Path,
) -> bool {
    for (name, expected) in env_deps {
        let current = std::env::var_os(name)
            .map(|v| normalize_text_paths(&v.to_string_lossy(), target_root, out_dir));
        if &current != expected {
            return false;
        }
    }
    true
}

#[derive(Clone, Debug)]
pub struct ArtifactSpec {
    /// Original absolute path on disk (inside target dir / out dir).
    pub path: PathBuf,
    /// Path relative to the normalized anchor root (`<OUT>` or `<TARGET>`).
    pub norm_key: String,
    /// Whether this is a `.d` depfile.
    pub is_depfile: bool,
}

#[derive(Default, Debug)]
pub struct CacheStats {
    pub primary_buckets: usize,
    pub total_entries: usize,
    pub total_bytes: u64,
    pub rlink_entries: usize,
    pub rlink_bytes: u64,
    pub cc_entries: usize,
    pub cc_bytes: u64,
    pub thinlto_bytes: u64,
}

fn windows_drive_letter(p: &Path) -> Option<char> {
    let raw = p.to_string_lossy();
    let s = strip_windows_verbatim(&raw);
    let b = s.as_bytes();
    if b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic() {
        Some((b[0] as char).to_ascii_uppercase())
    } else {
        None
    }
}

pub fn default_cas_dir(target_hint: Option<&Path>) -> PathBuf {
    if let Ok(d) = std::env::var("CARGO_NITRO_CAS_DIR")
        && !d.trim().is_empty()
    {
        return PathBuf::from(d);
    }
    if cfg!(windows) {
        let local_app = std::env::var("LOCALAPPDATA")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from);
        if let Some(target) = target_hint
            && let Some(t_drive) = windows_drive_letter(target)
        {
            let la_drive = local_app.as_deref().and_then(windows_drive_letter);
            if la_drive != Some(t_drive) {
                // Keep cache on the same drive as target/ so NTFS hard-links stay instant.
                return PathBuf::from(format!("{t_drive}:\\.cargo-nitro-cas"));
            }
        }
        if let Some(la) = local_app {
            return la.join("nitro").join("cas");
        }
        PathBuf::from("C:\\.cargo-nitro-cas")
    } else if let Ok(xdg) = std::env::var("XDG_CACHE_HOME")
        && !xdg.trim().is_empty()
    {
        PathBuf::from(xdg).join("nitro")
    } else if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        PathBuf::from(home).join(".cache").join("nitro")
    } else {
        PathBuf::from("/tmp/cargo-nitro-cas")
    }
}

pub fn primary_dir(cas_dir: &Path, primary_key: &str) -> PathBuf {
    let prefix = if primary_key.len() >= 2 {
        &primary_key[..2]
    } else {
        "00"
    };
    cas_dir.join("entries").join(prefix).join(primary_key)
}

/// Cached SHA-256 digest of `rustc -vV` stored in `<cas_dir>/rustc_ver/<path_hash>.txt`,
/// keyed by `(rustc_path, file_len, mtime_unix_nanos)`.
/// Avoids spawning `rustc -vV` on every crate in large workspaces.
pub fn rustc_version_digest(rustc: &str, cas_dir: &Path) -> io::Result<String> {
    let key_meta = file_len_and_mtime_nanos(Path::new(rustc));
    let mut ph = Hasher::new();
    ph.update_str(rustc);
    let path_hash = ph.finalize_hex();
    let cache_file = cas_dir.join("rustc_ver").join(format!("{path_hash}.txt"));

    if let Some((len, mtime)) = key_meta
        && let Ok(cached) = fs::read_to_string(&cache_file)
    {
        let parts: Vec<&str> = cached.trim().split('\t').collect();
        if parts.len() == 4
            && parts[0] == rustc
            && parts[1].parse::<u64>().ok() == Some(len)
            && parts[2].parse::<u128>().ok() == Some(mtime)
            && is_sha256_hex(parts[3])
        {
            return Ok(parts[3].to_string());
        }
    }

    let out = Command::new(rustc).arg("-vV").output()?;
    if !out.status.success() {
        return Err(io::Error::other("rustc -vV failed"));
    }
    let mut h = Hasher::new();
    h.update(&out.stdout);
    let digest = h.finalize_hex();

    if let Some((len, mtime)) = key_meta
        && let Some(parent) = cache_file.parent()
    {
        let _ = fs::create_dir_all(parent);
        let tmp = cache_file.with_extension(format!(
            "cn-tmp-{}-{}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let line = format!("{rustc}\t{len}\t{mtime}\t{digest}\n");
        if fs::write(&tmp, line).is_ok() {
            let _ = fs::rename(&tmp, &cache_file);
        } else {
            let _ = fs::remove_file(&tmp);
        }
    }

    Ok(digest)
}

/// Returns `true` if `s` looks like a valid 64-character SHA-256 hex digest.
pub fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn file_len_and_mtime_nanos(path: &Path) -> Option<(u64, u128)> {
    let meta = fs::metadata(path).ok()?;
    let len = meta.len();
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some((len, mtime))
}

fn sibling_temp_path(dst: &Path, tag: &str) -> PathBuf {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let name = dst
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "out".to_string());
    let file_name = format!(".{name}.{tag}-{pid}-{seq}");
    match dst.parent() {
        Some(parent) => parent.join(file_name),
        None => PathBuf::from(file_name),
    }
}

fn replace_file_atomic(tmp: &Path, dst: &Path) -> io::Result<()> {
    match fs::rename(tmp, dst) {
        Ok(()) => Ok(()),
        Err(e) if cfg!(windows) && e.kind() == io::ErrorKind::PermissionDenied && dst.exists() => {
            // Running executables or loaded proc-macro DLLs cannot be overwritten in place on
            // Windows, but can be moved aside while mapped.
            let old = sibling_temp_path(dst, "cn-old");
            fs::rename(dst, &old)?;
            match fs::rename(tmp, dst) {
                Ok(()) => {
                    let _ = fs::remove_file(&old);
                    Ok(())
                }
                Err(rename_err) => {
                    let _ = fs::rename(&old, dst);
                    Err(rename_err)
                }
            }
        }
        Err(e) => Err(e),
    }
}

fn hard_link_or_copy_inner(src: &Path, dst: &Path) -> io::Result<()> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = sibling_temp_path(dst, "cn-tmp");
    if fs::hard_link(src, &tmp).is_err() {
        let _ = fs::remove_file(&tmp);
        fs::copy(src, &tmp)?;
    }
    if let Err(e) = replace_file_atomic(&tmp, dst) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// Atomically link `src -> dst` via a sibling temp file + rename (or copy fallback across
/// volumes). Never pre-deletes `dst`, moves locked Windows binaries aside on `PermissionDenied`,
/// and retries with `\\?\` extended-length prefixes when paths exceed 240 chars on Windows.
pub fn hard_link_or_copy(src: &Path, dst: &Path) -> io::Result<()> {
    match hard_link_or_copy_inner(src, dst) {
        Ok(()) => Ok(()),
        Err(e) if cfg!(windows) => {
            let src_long = with_windows_long_path(src);
            let dst_long = with_windows_long_path(dst);
            if src_long != src || dst_long != dst {
                hard_link_or_copy_inner(&src_long, &dst_long)
            } else {
                Err(e)
            }
        }
        Err(e) => Err(e),
    }
}

/// Compute a full-content digest of a sorted list of input file paths.
/// Hashes files in parallel via `std::thread::scope` when `paths.len() > 4`.
/// Returns None if any listed file no longer exists or cannot be read.
pub fn hash_dep_list(paths: &[String], norm_fn: impl Fn(&str) -> String) -> Option<String> {
    let hashes: Vec<([u8; 32], u64)> = if paths.len() <= 4 {
        let mut out = Vec::with_capacity(paths.len());
        for p in paths {
            let path = Path::new(p);
            if !path.is_file() {
                return None;
            }
            let mut fh = Hasher::new();
            let len = fh.update_file(path).ok()?;
            out.push((fh.finalize(), len));
        }
        out
    } else {
        let cpus = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2);
        let workers = cpus.clamp(2, 8).min(paths.len());
        let chunk_size = paths.len().div_ceil(workers);
        let mut results: Vec<Option<([u8; 32], u64)>> = vec![None; paths.len()];
        std::thread::scope(|s| {
            for (chunk_paths, chunk_out) in
                paths.chunks(chunk_size).zip(results.chunks_mut(chunk_size))
            {
                s.spawn(move || {
                    for (p, slot) in chunk_paths.iter().zip(chunk_out.iter_mut()) {
                        let path = Path::new(p);
                        if !path.is_file() {
                            return;
                        }
                        let mut fh = Hasher::new();
                        if let Ok(len) = fh.update_file(path) {
                            *slot = Some((fh.finalize(), len));
                        } else {
                            return;
                        }
                    }
                });
            }
        });
        results.into_iter().collect::<Option<Vec<_>>>()?
    };

    let mut h = Hasher::new();
    for (p, (digest, len)) in paths.iter().zip(hashes.iter()) {
        h.update_str(&norm_fn(p));
        h.update(digest);
        h.update(&len.to_le_bytes());
    }
    Some(h.finalize_hex())
}

/// Try to find a valid CAS entry for `primary_key` whose entire recorded `.d` input file set
/// currently hashes identically byte-for-byte.
pub fn find_and_restore(
    cas_dir: &Path,
    primary_key: &str,
    target_root: &Path,
    out_dir: &Path,
    norm_fn: impl Fn(&str) -> String,
    rewrite_paths: impl Fn(&str) -> String,
) -> Option<(Vec<u8>, Vec<u8>)> {
    let pdir = primary_dir(cas_dir, primary_key);
    let rd = fs::read_dir(&pdir).ok()?;

    for ent in rd.flatten() {
        let edir = ent.path();
        if !edir.is_dir() {
            continue;
        }
        let dep_sig = ent.file_name().to_string_lossy().to_string();
        let deps_txt = match fs::read_to_string(edir.join("deps.txt")) {
            Ok(s) => s,
            Err(_) => continue,
        };
        let deps: Vec<String> = deps_txt
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| denorm_path(l, target_root, out_dir))
            .collect();
        let Some(current_sig) = hash_dep_list(&deps, &norm_fn) else {
            continue;
        };
        if current_sig != dep_sig {
            continue;
        }
        let env_deps_path = edir.join("env_deps.txt");
        if env_deps_path.is_file() {
            let Ok(raw_env) = fs::read_to_string(&env_deps_path) else {
                continue;
            };
            let recorded_env = crate::depfile::decode_env_deps(&raw_env);
            if !env_deps_match(&recorded_env, target_root, out_dir) {
                continue;
            }
        }
        let manifest = match fs::read_to_string(edir.join("manifest.tsv")) {
            Ok(s) => s,
            Err(_) => continue,
        };
        let strict_verify = std::env::var("CARGO_NITRO_STRICT_VERIFY").as_deref() == Ok("1");
        let mut ok = true;
        for (idx, line) in manifest.lines().enumerate() {
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() != 4 {
                ok = false;
                break;
            }
            let norm_key = parts[0];
            let expected_hash = parts[1];
            let Ok(expected_size) = parts[2].parse::<u64>() else {
                ok = false;
                break;
            };
            let is_depfile = parts[3] == "1";
            let src = edir.join("art").join(idx.to_string());
            let Ok(meta) = fs::metadata(&src) else {
                ok = false;
                break;
            };
            if !meta.is_file() || meta.len() != expected_size {
                ok = false;
                break;
            }
            // Entries are staged in `.tmp-*` and committed via atomic rename. Validate size by
            // default so hard-link hits stay O(1); opt into full SHA-256 re-verification with
            // `CARGO_NITRO_STRICT_VERIFY=1`.
            if strict_verify {
                if let Ok((got_hash, _)) = hash::hash_file_hex(&src) {
                    if got_hash != expected_hash {
                        ok = false;
                        break;
                    }
                } else {
                    ok = false;
                    break;
                }
            }
            let dst = denorm_path_buf(norm_key, target_root, out_dir);
            if is_depfile {
                if let Ok(raw) = fs::read_to_string(&src) {
                    let rewritten = rewrite_depfile_paths(&raw, target_root, out_dir);
                    if let Some(parent) = dst.parent() {
                        let _ = fs::create_dir_all(parent);
                    }
                    if fs::write(&dst, rewritten).is_err() {
                        ok = false;
                        break;
                    }
                } else {
                    ok = false;
                    break;
                }
            } else if hard_link_or_copy(&src, &dst).is_err() {
                ok = false;
                break;
            }
        }
        if !ok {
            continue;
        }
        let stdout = restore_bytes_paths(
            &fs::read(edir.join("stdout.bin")).unwrap_or_default(),
            &rewrite_paths,
        );
        let stderr = restore_bytes_paths(
            &fs::read(edir.join("stderr.bin")).unwrap_or_default(),
            &rewrite_paths,
        );
        touch_last_used(&edir);
        return Some((stdout, stderr));
    }
    None
}

/// Inputs required to atomically store a compiled crate entry in the CAS.
pub struct StoreRequest<'a> {
    pub cas_dir: &'a Path,
    pub primary_key: &'a str,
    pub dep_sig: &'a str,
    pub norm_deps: &'a [String],
    pub env_deps: &'a [(String, Option<String>)],
    pub artifacts: &'a [ArtifactSpec],
    pub stdout: &'a [u8],
    pub stderr: &'a [u8],
    pub target_root: &'a Path,
    pub out_dir: &'a Path,
}

/// Atomically store outputs + recorded `.d` deps + normalized stdout/stderr into the CAS.
pub fn store_entry(req: &StoreRequest<'_>) -> io::Result<()> {
    let StoreRequest {
        cas_dir,
        primary_key,
        dep_sig,
        norm_deps,
        env_deps,
        artifacts,
        stdout,
        stderr,
        target_root,
        out_dir,
    } = *req;
    let pdir = primary_dir(cas_dir, primary_key);
    let final_dir = pdir.join(dep_sig);
    if final_dir.is_dir() && final_dir.join("manifest.tsv").is_file() {
        return Ok(());
    }
    fs::create_dir_all(&pdir)?;
    let stage_dir = pdir.join(format!(
        ".tmp-{}-{}",
        std::process::id(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let art_dir = stage_dir.join("art");
    fs::create_dir_all(&art_dir)?;

    let mut manifest = String::new();
    for (idx, a) in artifacts.iter().enumerate() {
        if !a.path.is_file() {
            let _ = fs::remove_dir_all(&stage_dir);
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("missing output artifact: {}", a.path.display()),
            ));
        }
        let dst = art_dir.join(idx.to_string());
        let (digest, size) = if a.is_depfile {
            if let Ok(raw) = fs::read_to_string(&a.path) {
                let normalized = normalize_text_paths(&raw, target_root, out_dir);
                let bytes = normalized.as_bytes();
                let mut h = Hasher::new();
                h.update(bytes);
                let digest = h.finalize_hex();
                let size = bytes.len() as u64;
                fs::write(&dst, bytes)?;
                (digest, size)
            } else {
                let (digest, size) = hash::hash_file_hex(&a.path)?;
                hard_link_or_copy(&a.path, &dst)?;
                (digest, size)
            }
        } else {
            let (digest, size) = hash::hash_file_hex(&a.path)?;
            hard_link_or_copy(&a.path, &dst)?;
            (digest, size)
        };
        manifest.push_str(&format!(
            "{}\t{}\t{}\t{}\n",
            a.norm_key,
            digest,
            size,
            if a.is_depfile { "1" } else { "0" }
        ));
    }

    let norm_stdout = normalize_bytes_paths(stdout, target_root, out_dir);
    let norm_stderr = normalize_bytes_paths(stderr, target_root, out_dir);
    fs::write(stage_dir.join("deps.txt"), norm_deps.join("\n"))?;
    if !env_deps.is_empty() {
        let norm_env: Vec<(String, Option<String>)> = env_deps
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    v.as_deref()
                        .map(|s| normalize_text_paths(s, target_root, out_dir)),
                )
            })
            .collect();
        fs::write(
            stage_dir.join("env_deps.txt"),
            crate::depfile::encode_env_deps(&norm_env),
        )?;
    }
    fs::write(stage_dir.join("manifest.tsv"), manifest)?;
    fs::write(stage_dir.join("stdout.bin"), norm_stdout)?;
    fs::write(stage_dir.join("stderr.bin"), norm_stderr)?;
    fs::write(
        stage_dir.join(".last_used"),
        format!("{}\n", now_unix_secs()),
    )?;

    if final_dir.exists() {
        let _ = fs::remove_dir_all(&stage_dir);
        return Ok(());
    }
    if fs::rename(&stage_dir, &final_dir).is_err() {
        let _ = fs::remove_dir_all(&stage_dir);
    }
    ensure_cachedir_tag(cas_dir);
    maybe_auto_prune(cas_dir);
    Ok(())
}

fn replace_ascii_case_insensitive(haystack: &str, needle: &str, replacement: &str) -> String {
    if needle.is_empty() || haystack.len() < needle.len() {
        return haystack.to_string();
    }
    let hb = haystack.as_bytes();
    let nb = needle.as_bytes();
    let mut out = String::with_capacity(haystack.len());
    let mut i = 0;
    while i + nb.len() <= hb.len() {
        if haystack.is_char_boundary(i)
            && haystack.is_char_boundary(i + nb.len())
            && hb[i..i + nb.len()].eq_ignore_ascii_case(nb)
        {
            out.push_str(replacement);
            i += nb.len();
        } else {
            let ch = haystack[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    if i < hb.len() {
        out.push_str(&haystack[i..]);
    }
    out
}

/// Normalize occurrences of `out_dir` and `target_root` in text (depfiles, stdout, stderr)
/// to `<OUT>` and `<TARGET>`. Handles JSON-escaped `\\`, raw `\`, and forward-slash `/` forms.
/// Replaces `<OUT>` before `<TARGET>` since `out_dir` is typically nested inside `target_root`.
pub fn normalize_text_paths(raw: &str, target_root: &Path, out_dir: &Path) -> String {
    let mut s = raw.to_string();
    for (token, path) in [("<OUT>", out_dir), ("<TARGET>", target_root)] {
        let base = path.to_string_lossy();
        let trimmed = strip_windows_verbatim(base.trim_end_matches(['\\', '/']));
        if trimmed.is_empty() {
            continue;
        }
        let fwd = trimmed.replace('\\', "/");
        let bwd = trimmed.replace('/', "\\");
        let json_esc = bwd.replace('\\', "\\\\");
        // On Windows, also match canonicalized `\\?\` verbatim forms (longest / most-escaped first).
        if cfg!(windows) && !bwd.starts_with(r"\\") {
            let verb_bwd = format!(r"\\?\{bwd}");
            let verb_json = verb_bwd.replace('\\', "\\\\");
            let verb_fwd = format!("//?/{fwd}");
            s = replace_ascii_case_insensitive(&s, &verb_json, token);
            s = replace_ascii_case_insensitive(&s, &verb_bwd, token);
            s = replace_ascii_case_insensitive(&s, &verb_fwd, token);
        }
        // Longest / most-escaped form first so `\\` is consumed before `\`.
        s = replace_ascii_case_insensitive(&s, &json_esc, token);
        if bwd != json_esc {
            s = replace_ascii_case_insensitive(&s, &bwd, token);
        }
        if fwd != bwd && fwd != json_esc {
            s = replace_ascii_case_insensitive(&s, &fwd, token);
        }
    }
    s
}

/// Rewrite `<OUT>` and `<TARGET>` tokens inside `.d` depfiles using forward slashes so Cargo's
/// depfile parser never interprets Windows backslashes (`\T`, `\b`, etc.) as escape sequences.
pub fn rewrite_depfile_paths(raw: &str, target_root: &Path, out_dir: &Path) -> String {
    if !raw.contains("<OUT>") && !raw.contains("<TARGET>") {
        return raw.to_string();
    }
    let out_fwd = out_dir
        .to_string_lossy()
        .trim_end_matches(['\\', '/'])
        .replace('\\', "/");
    let target_fwd = target_root
        .to_string_lossy()
        .trim_end_matches(['\\', '/'])
        .replace('\\', "/");
    let mut out = String::with_capacity(raw.len() + 32);
    let mut rest = raw;
    while !rest.is_empty() {
        let next_out = rest.find("<OUT>");
        let next_tgt = rest.find("<TARGET>");
        let (pos, tok_len, rep) = match (next_out, next_tgt) {
            (Some(a), Some(b)) if a <= b => (a, 5, out_fwd.as_str()),
            (Some(_), Some(b)) => (b, 8, target_fwd.as_str()),
            (Some(a), None) => (a, 5, out_fwd.as_str()),
            (None, Some(b)) => (b, 8, target_fwd.as_str()),
            (None, None) => {
                out.push_str(rest);
                break;
            }
        };
        out.push_str(&rest[..pos]);
        out.push_str(rep);
        rest = &rest[pos + tok_len..];
    }
    out
}

/// Rewrite `<OUT>` and `<TARGET>` tokens back to the current `out_dir` and `target_root`.
/// For JSON lines (Cargo `--error-format=json`), emits JSON-escaped `\\` paths so artifact
/// notifications remain valid JSON on Windows.
pub fn rewrite_text_paths(raw: &str, target_root: &Path, out_dir: &Path) -> String {
    let out_raw = out_dir.to_string_lossy();
    let out_trim = out_raw.trim_end_matches(['\\', '/']);
    let out_json = out_trim.replace('\\', "\\\\");

    let target_raw = target_root.to_string_lossy();
    let target_trim = target_raw.trim_end_matches(['\\', '/']);
    let target_json = target_trim.replace('\\', "\\\\");

    if !raw.contains("<OUT>") && !raw.contains("<TARGET>") {
        return raw.to_string();
    }

    let mut result = String::with_capacity(raw.len() + 64);
    for chunk in raw.split_inclusive('\n') {
        let trimmed = chunk.trim();
        let is_json = trimmed.starts_with('{') && trimmed.ends_with('}');
        let (rep_out, rep_target) = if is_json {
            (out_json.as_str(), target_json.as_str())
        } else {
            (out_trim, target_trim)
        };
        let line = chunk
            .replace("<OUT>", rep_out)
            .replace("<TARGET>", rep_target);
        result.push_str(&line);
    }
    result
}

fn normalize_bytes_paths(bytes: &[u8], target_root: &Path, out_dir: &Path) -> Vec<u8> {
    match std::str::from_utf8(bytes) {
        Ok(s) => normalize_text_paths(s, target_root, out_dir).into_bytes(),
        Err(_) => bytes.to_vec(),
    }
}

fn restore_bytes_paths(bytes: &[u8], rewrite_paths: &impl Fn(&str) -> String) -> Vec<u8> {
    match std::str::from_utf8(bytes) {
        Ok(s) => rewrite_paths(s).into_bytes(),
        Err(_) => bytes.to_vec(),
    }
}

fn strip_path_prefix_ci<'a>(path: &'a str, prefix: &str) -> Option<&'a str> {
    if prefix.is_empty() || path.len() < prefix.len() {
        return None;
    }
    if !path.is_char_boundary(prefix.len()) {
        return None;
    }
    if !path[..prefix.len()].eq_ignore_ascii_case(prefix) {
        return None;
    }
    let rest = &path[prefix.len()..];
    if rest.is_empty() || rest.starts_with('/') {
        Some(rest)
    } else {
        None
    }
}

pub fn norm_path(p: &str, target_root: &Path, out_dir: &Path) -> String {
    let ps = normalize_lexical(p);
    let ts = normalize_lexical(&target_root.to_string_lossy())
        .trim_end_matches('/')
        .to_string();
    let os = normalize_lexical(&out_dir.to_string_lossy())
        .trim_end_matches('/')
        .to_string();
    if let Some(rest) = strip_path_prefix_ci(&ps, &os) {
        return format!("<OUT>{rest}");
    }
    if let Some(rest) = strip_path_prefix_ci(&ps, &ts) {
        return format!("<TARGET>{rest}");
    }
    ps
}

fn denorm_path(p: &str, target_root: &Path, out_dir: &Path) -> String {
    let join = |base: &Path, rest: &str| {
        let base_s = base.to_string_lossy();
        let trimmed = base_s.trim_end_matches(['\\', '/']);
        if cfg!(windows) {
            format!("{trimmed}{}", rest.replace('/', "\\"))
        } else {
            format!("{trimmed}{rest}")
        }
    };
    if let Some(rest) = p.strip_prefix("<OUT>") {
        return join(out_dir, rest);
    }
    if let Some(rest) = p.strip_prefix("<TARGET>") {
        return join(target_root, rest);
    }
    p.to_string()
}

fn denorm_path_buf(p: &str, target_root: &Path, out_dir: &Path) -> PathBuf {
    PathBuf::from(denorm_path(p, target_root, out_dir))
}

fn dir_size_bytes(dir: &Path) -> u64 {
    let Ok(rd) = fs::read_dir(dir) else {
        return 0;
    };
    let mut sum = 0u64;
    for ent in rd.flatten() {
        let p = ent.path();
        if let Ok(m) = fs::symlink_metadata(&p) {
            if m.is_file() {
                sum = sum.saturating_add(m.len());
            } else if m.is_dir() {
                sum = sum.saturating_add(dir_size_bytes(&p));
            }
        }
    }
    sum
}

pub fn stats(cas_dir: &Path) -> CacheStats {
    let mut st = CacheStats::default();
    let entries_root = cas_dir.join("entries");
    if let Ok(prefixes) = fs::read_dir(entries_root) {
        for p in prefixes.flatten() {
            let Ok(buckets) = fs::read_dir(p.path()) else {
                continue;
            };
            for b in buckets.flatten() {
                st.primary_buckets += 1;
                let Ok(subs) = fs::read_dir(b.path()) else {
                    continue;
                };
                for sub in subs.flatten() {
                    if !sub.path().is_dir() {
                        continue;
                    }
                    st.total_entries += 1;
                    if let Ok(manifest) = fs::read_to_string(sub.path().join("manifest.tsv")) {
                        for line in manifest.lines() {
                            if let Some(sz) =
                                line.split('\t').nth(2).and_then(|s| s.parse::<u64>().ok())
                            {
                                st.total_bytes += sz;
                            }
                        }
                    }
                }
            }
        }
    }
    let rlink_root = cas_dir.join("rlink");
    if let Ok(prefixes) = fs::read_dir(rlink_root) {
        for p in prefixes.flatten() {
            let Ok(buckets) = fs::read_dir(p.path()) else {
                continue;
            };
            for b in buckets.flatten() {
                let Ok(subs) = fs::read_dir(b.path()) else {
                    continue;
                };
                for sub in subs.flatten() {
                    if !sub.path().is_dir() {
                        continue;
                    }
                    let name = sub.file_name().to_string_lossy().to_string();
                    if name.starts_with(".tmp-") {
                        continue;
                    }
                    st.rlink_entries += 1;
                    if let Ok(manifest) = fs::read_to_string(sub.path().join("manifest.tsv")) {
                        for line in manifest.lines() {
                            if let Some(sz) =
                                line.split('\t').nth(2).and_then(|s| s.parse::<u64>().ok())
                            {
                                st.rlink_bytes = st.rlink_bytes.saturating_add(sz);
                            }
                        }
                    }
                }
            }
        }
    }
    let cc_root = cas_dir.join("cc");
    if let Ok(prefixes) = fs::read_dir(cc_root) {
        for p in prefixes.flatten() {
            let Ok(buckets) = fs::read_dir(p.path()) else {
                continue;
            };
            for b in buckets.flatten() {
                let bp = b.path();
                if !bp.is_dir() {
                    continue;
                }
                let name = b.file_name().to_string_lossy().to_string();
                if name.starts_with(".tmp-") {
                    continue;
                }
                st.cc_entries += 1;
                if let Ok(meta) = fs::metadata(bp.join("out.obj")) {
                    st.cc_bytes = st.cc_bytes.saturating_add(meta.len());
                }
            }
        }
    }
    let thinlto_root = cas_dir.join("thinlto");
    if thinlto_root.is_dir() {
        st.thinlto_bytes = dir_size_bytes(&thinlto_root);
    }
    st
}

pub fn clear(cas_dir: &Path) -> io::Result<()> {
    for sub in ["entries", "rlink", "cc", "thinlto"] {
        let p = cas_dir.join(sub);
        if p.exists() {
            fs::remove_dir_all(p)?;
        }
    }
    Ok(())
}

/// Plan for size-cap LRU and optional max-age TTL CAS eviction.
#[derive(Debug, Default)]
pub struct PrunePlan {
    pub to_remove: Vec<(PathBuf, u64)>,
    pub total_bytes: u64,
    pub freed_bytes: u64,
}

/// Compute which CAS entries would be evicted for `max_bytes` (`0` = disabled) and `max_age_secs`
/// (`None` or `Some(0)` = disabled) without deleting anything.
pub fn plan_prune(
    cas_dir: &Path,
    max_bytes: u64,
    max_age_secs: Option<u64>,
) -> io::Result<PrunePlan> {
    let entries_root = cas_dir.join("entries");
    let rlink_root = cas_dir.join("rlink");
    let cc_root = cas_dir.join("cc");
    if !entries_root.is_dir() && !rlink_root.is_dir() && !cc_root.is_dir() {
        return Ok(PrunePlan::default());
    }
    let max_age = max_age_secs.filter(|&a| a > 0);
    if max_bytes == 0 && max_age.is_none() {
        return Ok(PrunePlan::default());
    }

    let now = now_unix_secs();
    let mut entries: Vec<(PathBuf, u64, u64)> = Vec::new();
    let mut to_remove: Vec<(PathBuf, u64)> = Vec::new();
    let mut total_bytes: u64 = 0;

    if entries_root.is_dir() {
        for p in fs::read_dir(&entries_root)?.flatten() {
            let p_path = p.path();
            if !p_path.is_dir() {
                continue;
            }
            let Ok(buckets) = fs::read_dir(&p_path) else {
                continue;
            };
            for b in buckets.flatten() {
                let b_path = b.path();
                if !b_path.is_dir() {
                    continue;
                }
                let Ok(subs) = fs::read_dir(&b_path) else {
                    continue;
                };
                for sub in subs.flatten() {
                    let s_path = sub.path();
                    if !s_path.is_dir() {
                        continue;
                    }
                    let name = sub.file_name().to_string_lossy().to_string();
                    if name.starts_with(".tmp-") {
                        let ts = read_last_used_secs(&s_path);
                        if now.saturating_sub(ts) > STALE_TMP_AGE_SECS {
                            to_remove.push((s_path, 0));
                        }
                        continue;
                    }
                    let mut sz: u64 = 0;
                    if let Ok(manifest) = fs::read_to_string(s_path.join("manifest.tsv")) {
                        for line in manifest.lines() {
                            if let Some(v) =
                                line.split('\t').nth(2).and_then(|s| s.parse::<u64>().ok())
                            {
                                sz = sz.saturating_add(v);
                            }
                        }
                    }
                    let ts = read_last_used_secs(&s_path);
                    total_bytes = total_bytes.saturating_add(sz);
                    entries.push((s_path, ts, sz));
                }
            }
        }
    }

    if rlink_root.is_dir() {
        for p in fs::read_dir(&rlink_root)?.flatten() {
            let p_path = p.path();
            if !p_path.is_dir() {
                continue;
            }
            let Ok(buckets) = fs::read_dir(&p_path) else {
                continue;
            };
            for b in buckets.flatten() {
                let b_path = b.path();
                if !b_path.is_dir() {
                    continue;
                }
                let Ok(subs) = fs::read_dir(&b_path) else {
                    continue;
                };
                for sub in subs.flatten() {
                    let s_path = sub.path();
                    if !s_path.is_dir() {
                        continue;
                    }
                    let name = sub.file_name().to_string_lossy().to_string();
                    if name.starts_with(".tmp-") {
                        let ts = read_last_used_secs(&s_path);
                        if now.saturating_sub(ts) > STALE_TMP_AGE_SECS {
                            to_remove.push((s_path, 0));
                        }
                        continue;
                    }
                    let mut sz: u64 = 0;
                    if let Ok(manifest) = fs::read_to_string(s_path.join("manifest.tsv")) {
                        for line in manifest.lines() {
                            if let Some(v) =
                                line.split('\t').nth(2).and_then(|s| s.parse::<u64>().ok())
                            {
                                sz = sz.saturating_add(v);
                            }
                        }
                    }
                    let ts = read_last_used_secs(&s_path);
                    total_bytes = total_bytes.saturating_add(sz);
                    entries.push((s_path, ts, sz));
                }
            }
        }
    }

    if cc_root.is_dir() {
        for p in fs::read_dir(&cc_root)?.flatten() {
            let p_path = p.path();
            if !p_path.is_dir() {
                continue;
            }
            let Ok(subs) = fs::read_dir(&p_path) else {
                continue;
            };
            for sub in subs.flatten() {
                let s_path = sub.path();
                if !s_path.is_dir() {
                    continue;
                }
                let name = sub.file_name().to_string_lossy().to_string();
                if name.starts_with(".tmp-") {
                    let ts = read_last_used_secs(&s_path);
                    if now.saturating_sub(ts) > STALE_TMP_AGE_SECS {
                        to_remove.push((s_path, 0));
                    }
                    continue;
                }
                let sz = fs::metadata(s_path.join("out.obj"))
                    .map(|m| m.len())
                    .unwrap_or(0);
                let ts = read_last_used_secs(&s_path);
                total_bytes = total_bytes.saturating_add(sz);
                entries.push((s_path, ts, sz));
            }
        }
    }

    entries.sort_by_key(|(_, ts, _)| *ts);

    let mut kept = Vec::new();
    let mut remaining = total_bytes;
    let mut freed_bytes = 0u64;

    // 1. Apply optional TTL eviction (saturating negative clock skew to 0).
    for (dir, ts, sz) in entries {
        if let Some(age_limit) = max_age
            && now.saturating_sub(ts) > age_limit
        {
            remaining = remaining.saturating_sub(sz);
            freed_bytes = freed_bytes.saturating_add(sz);
            to_remove.push((dir, sz));
        } else {
            kept.push((dir, ts, sz));
        }
    }

    // 2. Apply size-cap LRU eviction down to 85% to avoid thrashing on every write.
    if max_bytes > 0 && remaining > max_bytes {
        let target_bytes = (max_bytes / 100) * 85 + ((max_bytes % 100) * 85) / 100;
        for (dir, _, sz) in kept {
            if remaining <= target_bytes {
                break;
            }
            remaining = remaining.saturating_sub(sz);
            freed_bytes = freed_bytes.saturating_add(sz);
            to_remove.push((dir, sz));
        }
    }

    Ok(PrunePlan {
        to_remove,
        total_bytes,
        freed_bytes,
    })
}

/// Execute eviction for both `max_bytes` (`0` = disabled) and optional `max_age_secs`.
/// Returns `(removed_entries, freed_bytes)`.
pub fn prune_with_policy(
    cas_dir: &Path,
    max_bytes: u64,
    max_age_secs: Option<u64>,
) -> io::Result<(usize, u64)> {
    let plan = plan_prune(cas_dir, max_bytes, max_age_secs)?;
    let mut removed = 0usize;
    let mut freed = 0u64;
    for (dir, sz) in plan.to_remove {
        if fs::remove_dir_all(&dir).is_ok() {
            removed += 1;
            freed = freed.saturating_add(sz);
            // Best-effort cleanup of empty parent bucket / prefix dirs.
            if let Some(bucket) = dir.parent()
                && fs::remove_dir(bucket).is_ok()
                && let Some(prefix) = bucket.parent()
            {
                let _ = fs::remove_dir(prefix);
            }
        }
    }
    Ok((removed, freed))
}

/// Evict least-recently-used CAS entries when total bytes exceed `max_bytes`,
/// pruning down to 85% of `max_bytes` to avoid thrashing on every write.
/// Also enforces `CARGO_NITRO_MAX_AGE_DAYS` if configured. Returns `(removed_entries, freed_bytes)`.
#[cfg(test)]
pub fn prune_to_limit(cas_dir: &Path, max_bytes: u64) -> io::Result<(usize, u64)> {
    prune_with_policy(cas_dir, max_bytes, max_cache_age_secs())
}

/// Opportunistically run `prune_to_limit` at most once per `AUTO_PRUNE_INTERVAL_SECS`.
/// Uses a non-blocking exclusive file lock on `<cas_dir>/.prune.lock` so concurrent wrapper
/// processes immediately skip eviction instead of racing on directory walks.
pub fn maybe_auto_prune(cas_dir: &Path) {
    let limit = max_cache_bytes();
    let max_age = max_cache_age_secs();
    if limit == 0 && max_age.is_none() {
        return;
    }
    if fs::create_dir_all(cas_dir).is_err() {
        return;
    }
    let lock_path = cas_dir.join(".prune.lock");
    let Ok(lock_file): io::Result<File> = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
    else {
        return;
    };
    if lock_file.try_lock().is_err() {
        return;
    }
    let marker = cas_dir.join(".last_prune");
    let now = now_unix_secs();
    if let Ok(s) = fs::read_to_string(&marker)
        && let Ok(last) = s.trim().parse::<u64>()
        && now.saturating_sub(last) < AUTO_PRUNE_INTERVAL_SECS
    {
        return;
    }
    let _ = fs::write(&marker, format!("{now}\n"));
    let _ = prune_with_policy(cas_dir, limit, max_age);
}
