//! On-disk cache for parsed dictionary indexes.
//!
//! Opening a dictionary only memory-maps the container; the headword index is
//! built on first use by inflating the key section, decoding every headword,
//! sorting the ids and lowercasing the words. That work is deterministic for
//! an unchanged file, so the result is written next to a cache keyed by the
//! canonical path and validated against the file's length and mtime. A stale
//! or damaged entry is ignored and rebuilt.
//!
//! The cache is best effort: every error path falls back to building in
//! memory, and writes are atomic so a crash never leaves a torn entry.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::LazyLock;

/// A single entry above this size is not cached; it would evict everything
/// else to save one dictionary.
const MAX_ENTRY: u64 = 256 << 20;
/// Total cached bytes kept before the oldest entries are dropped.
const MAX_TOTAL: u64 = 2 << 30;

static DIR: LazyLock<Option<PathBuf>> = LazyLock::new(|| {
    // Unit tests must not write into the developer's cache directory.
    if cfg!(test) || std::env::var_os("DIVI_NO_CACHE").is_some() {
        return None;
    }
    if let Some(raw) = std::env::var_os("DIVI_CACHE_DIR") {
        return Some(PathBuf::from(raw).join("keys"));
    }
    default_root().map(|root| root.join("keys"))
});
static PRUNED: AtomicBool = AtomicBool::new(false);
static WRITES: AtomicU64 = AtomicU64::new(0);

/// Cache root: `$DIVI_CACHE_DIR`, else the platform cache directory. `None`
/// when caching is disabled (`DIVI_NO_CACHE`) or no home directory is known.
pub(crate) fn dir() -> Option<&'static Path> {
    DIR.as_deref()
}

fn default_root() -> Option<PathBuf> {
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        return Some(PathBuf::from(local).join("divi").join("cache"));
    }
    if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME") {
        return Some(PathBuf::from(xdg).join("divi"));
    }
    std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join(".cache").join("divi"))
}

/// FNV-1a, 64 bit. Stable across runs and platforms, unlike `DefaultHasher`,
/// so a cache written by one build is found by the next.
pub(crate) fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Cache slot name for a canonical path.
pub(crate) fn slot(path: &Path) -> String {
    format!("{:016x}", fnv1a(path.to_string_lossy().as_bytes()))
}

/// Read one entry. Any error, including a partial write from a crash, reads
/// as a miss.
pub(crate) fn load(path: &Path) -> Option<Vec<u8>> {
    let bytes = fs::read(path).ok()?;
    if bytes.len() as u64 > MAX_ENTRY {
        return None;
    }
    Some(bytes)
}

/// Write one entry atomically, then trim the directory once per process.
pub(crate) fn store(path: &Path, bytes: &[u8]) {
    if bytes.len() as u64 > MAX_ENTRY {
        return;
    }
    let Some(parent) = path.parent() else {
        return;
    };
    if fs::create_dir_all(parent).is_err() {
        return;
    }
    let tmp = path.with_extension(format!(
        "tmp{}-{}",
        std::process::id(),
        WRITES.fetch_add(1, Ordering::Relaxed)
    ));
    let written = (|| -> std::io::Result<()> {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_data()?;
        drop(file);
        fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
        return;
    }
    if !PRUNED.swap(true, Ordering::Relaxed) {
        prune(parent);
    }
}

/// Delete the oldest entries until the directory fits in `MAX_TOTAL`.
fn prune(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(std::time::SystemTime, u64, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let meta = entry.metadata().ok()?;
            if !meta.is_file() {
                return None;
            }
            Some((meta.modified().ok()?, meta.len(), entry.path()))
        })
        .collect();
    let mut total: u64 = files.iter().map(|(_, len, _)| *len).sum();
    if total <= MAX_TOTAL {
        return;
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    for (_, len, path) in files {
        if total <= MAX_TOTAL {
            break;
        }
        if fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(len);
        }
    }
}
