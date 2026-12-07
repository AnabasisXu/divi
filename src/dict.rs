//! One loaded dictionary: its .mdx, the lazy resource and gloss caches, and
//! the HTTP validators derived from the files behind it.
//!
//! The web layer, the tool layer, `reverse` and `plan` all take `&Dict`; none of
//! them owns it. Keeping the caches here means a cache policy has one home.

use crate::gloss::GlossIndex;
use crate::mdict::{load_resources, norm_res, Mdx, Resources};
use std::ffi::OsStr;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub(crate) struct Dict {
    pub(crate) id: usize,
    /// File name without extension, shown in the picker and status bar.
    pub(crate) name: String,
    pub(crate) path: PathBuf,
    pub(crate) mdx: Mdx,
    /// .mdd archives, indexed on first resource request.
    resources: OnceLock<Resources>,
    /// Body inverted index, built on the first gloss search; `None` means the
    /// postings would exceed the memory budget or the build failed.
    gloss: OnceLock<Option<GlossIndex>>,
    /// Identity of the files behind `id`. Resource URLs carry only the runtime
    /// dictionary index, so this is what tells the browser's cache that the
    /// dictionary occupying that index has been replaced. Computed on the
    /// first resource request; a server start with a thousand dictionaries
    /// never needs it.
    fingerprint: OnceLock<String>,
}

/// One resource body plus the headers the HTTP layer should send.
pub(crate) struct ResourceBody {
    pub(crate) bytes: Vec<u8>,
    pub(crate) mime: &'static str,
    pub(crate) cache: &'static str,
    /// Validator for the .mdd copy; `None` for hot-reload overrides, which are
    /// already `no-store` and come from disk on every request.
    pub(crate) etag: Option<String>,
}

/// Result of resolving `/api/d/N/res/<rel>`: a body, a miss, or a read failure.
pub(crate) enum ResourceLookup {
    Found(ResourceBody),
    Missing,
    Failed(String),
}

impl Dict {
    pub(crate) fn new(id: usize, path: PathBuf, mdx: Mdx) -> Dict {
        let name = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.to_string_lossy().into_owned());
        Dict {
            id,
            name,
            path,
            mdx,
            resources: OnceLock::new(),
            gloss: OnceLock::new(),
            fingerprint: OnceLock::new(),
        }
    }

    fn resources(&self) -> &Resources {
        self.resources.get_or_init(|| load_resources(&self.path))
    }

    /// Whole-body index for `search_glosses`, built once on first use. `None`
    /// records a dictionary too large for the postings budget, so later calls
    /// do not retry the build.
    pub(crate) fn gloss(&self) -> Option<&GlossIndex> {
        self.gloss.get_or_init(|| GlossIndex::build(self)).as_ref()
    }

    /// Resolve a resource path once: normalize, prefer a disk CSS/JS override,
    /// then fall back to the .mdd archives.
    pub(crate) fn resource(&self, rel: &str) -> ResourceLookup {
        let rel = rel.trim_start_matches(['/', '\\']);
        if rel.is_empty() || rel.contains("..") {
            return ResourceLookup::Missing;
        }
        if let Some(body) = self.disk_resource(rel) {
            return ResourceLookup::Found(body);
        }
        let key = norm_res(rel);
        let resources = self.resources();
        match resources.read(&key) {
            Some(Ok(bytes)) => ResourceLookup::Found(ResourceBody {
                bytes,
                mime: mime_of(&key),
                // Revalidate every use: the URL is keyed by dictionary index,
                // not identity, so a long-lived entry may belong to whatever
                // dictionary held this index when it was cached.
                cache: "no-cache",
                etag: Some(resource_etag(
                    self.fingerprint.get_or_init(|| dict_fingerprint(&self.path)),
                    &key,
                )),
            }),
            Some(Err(e)) => ResourceLookup::Failed(format!("READ_ERROR: {e}")),
            None => ResourceLookup::Missing,
        }
    }

    /// Only hot-reloadable files are taken from disk; anything else keeps
    /// coming from the .mdd.
    fn disk_resource(&self, rel: &str) -> Option<ResourceBody> {
        if !is_hot_reloadable(Path::new(rel)) {
            return None;
        }
        let dir = self.path.parent()?;
        let root = fs::canonicalize(dir).ok()?;
        let file = fs::canonicalize(dir.join(rel)).ok()?;
        if !file.starts_with(&root) {
            return None;
        }
        let bytes = fs::read(&file).ok()?;
        Some(ResourceBody {
            bytes,
            mime: mime_of(rel),
            cache: "no-store",
            etag: None,
        })
    }
}

/// Extensions whose edits take effect without a restart: they are served from
/// disk when present and their save triggers a reload broadcast. One list, so
/// the server and the watcher cannot disagree about what is hot.
const HOT_EXTENSIONS: [&str; 2] = ["css", "js"];

pub(crate) fn is_hot_reloadable(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| HOT_EXTENSIONS.iter().any(|h| e.eq_ignore_ascii_case(h)))
        .unwrap_or(false)
}

/// Identity of a dictionary's files, used as the HTTP validator for its
/// resources. Metadata only: hashing a 50 MB .mdd on every start would cost
/// more than it buys, and replacing a file always moves its size or mtime.
fn dict_fingerprint(path: &Path) -> String {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    let own = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    own.hash(&mut h);
    hash_file_meta(&own, &mut h);
    if let (Some(dir), Some(stem)) = (own.parent(), own.file_stem()) {
        if let Ok(entries) = fs::read_dir(dir) {
            let mut archives: Vec<PathBuf> = entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|p| is_archive_of(p, stem))
                .collect();
            archives.sort();
            for archive in archives {
                archive.file_name().hash(&mut h);
                hash_file_meta(&archive, &mut h);
            }
        }
    }
    format!("{:016x}", h.finish())
}

fn hash_file_meta(path: &Path, h: &mut impl Hasher) {
    match fs::metadata(path) {
        Ok(meta) => {
            meta.len().hash(h);
            if let Ok(modified) = meta.modified() {
                if let Ok(since) = modified.duration_since(std::time::UNIX_EPOCH) {
                    since.as_secs().hash(h);
                    since.subsec_nanos().hash(h);
                }
            }
        }
        Err(_) => path.hash(h),
    }
}

/// `<stem>.mdd`, `<stem>.1.mdd`, … — the archives `load_resources` reads.
fn is_archive_of(path: &Path, stem: &OsStr) -> bool {
    let (Some(name), Some(stem)) = (path.file_name().and_then(|n| n.to_str()), stem.to_str())
    else {
        return false;
    };
    match name.strip_prefix(stem) {
        Some(rest) => rest.starts_with('.') && name.to_ascii_lowercase().ends_with(".mdd"),
        None => false,
    }
}

fn resource_etag(fingerprint: &str, key: &str) -> String {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut h);
    format!("W/\"{fingerprint}-{:08x}\"", h.finish() as u32)
}


fn mime_of(name: &str) -> &'static str {
    match name.rsplit('.').next() {
        Some("html") | Some("htm") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js") => "application/javascript; charset=utf-8",
        Some("json") => "application/json",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("svg") => "image/svg+xml",
        Some("webp") => "image/webp",
        Some("bmp") => "image/bmp",
        Some("ico") => "image/x-icon",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        Some("ttf") => "font/ttf",
        Some("otf") => "font/otf",
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        Some("mp4") => "video/mp4",
        Some("pdf") => "application/pdf",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A dictionary is identified by its files, not by the index the URL
    /// carries: replacing the .mdx/.mdd behind `d/0` must change the tag.
    #[test]
    fn fingerprint_tracks_the_files() {
        let dir = std::env::temp_dir().join(format!("divi-fingerprint-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.mdx");
        let b = dir.join("b.mdx");
        fs::write(&a, b"1").unwrap();
        fs::write(&b, b"22").unwrap();

        let first = dict_fingerprint(&a);
        assert_eq!(first, dict_fingerprint(&a), "stable for the same file");
        assert_ne!(first, dict_fingerprint(&b), "different file, different tag");

        fs::write(&a, b"333").unwrap();
        let replaced = dict_fingerprint(&a);
        assert_ne!(first, replaced, "replaced .mdx, new tag");

        fs::write(dir.join("a.mdd"), b"x").unwrap();
        assert_ne!(replaced, dict_fingerprint(&a), "its .mdd is part of the tag");
        fs::write(dir.join("other.mdd"), b"x").unwrap();
        let with_own = dict_fingerprint(&a);
        fs::write(dir.join("other.mdd"), b"yy").unwrap();
        assert_eq!(with_own, dict_fingerprint(&a), "another dictionary's .mdd is not");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hot_reloadable_matches_disk_override() {
        for ext in ["css", "js", "CSS", "JS"] {
            assert!(is_hot_reloadable(Path::new(&format!("a.{ext}"))), "{ext}");
        }
        for ext in ["txt", "png", "mdd", ""] {
            assert!(!is_hot_reloadable(Path::new(&format!("a.{ext}"))), "{ext}");
        }
    }
}
