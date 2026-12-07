//! MDict container reader: `.mdx` entries and `.mdd` resources.
//!
//! Opening a container parses the header and block tables only; the key section
//! is decompressed on first lookup. Resources are indexed on first request.

use crate::cache;
use encoding_rs::Encoding;
use flate2::read::ZlibDecoder;
use memmap2::Mmap;
use ripemd::{Digest, Ripemd128};
use std::collections::HashMap;
use std::fs;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::UNIX_EPOCH;

fn be_u16(d: &[u8], i: usize) -> u16 {
    u16::from_be_bytes([d[i], d[i + 1]])
}
fn be_u32(d: &[u8], i: usize) -> u32 {
    u32::from_be_bytes([d[i], d[i + 1], d[i + 2], d[i + 3]])
}
fn be_u64(d: &[u8], i: usize) -> u64 {
    u64::from_be_bytes(d[i..i + 8].try_into().unwrap())
}
fn le_u32(d: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([d[i], d[i + 1], d[i + 2], d[i + 3]])
}
fn truncated() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "truncated container")
}
fn need(d: &[u8], at: usize, n: usize) -> io::Result<()> {
    match at.checked_add(n) {
        Some(end) if end <= d.len() => Ok(()),
        _ => Err(truncated()),
    }
}
fn be_u16_at(d: &[u8], i: usize) -> io::Result<usize> {
    need(d, i, 2)?;
    Ok(be_u16(d, i) as usize)
}
fn le_u32_at(d: &[u8], i: usize) -> io::Result<u32> {
    need(d, i, 4)?;
    Ok(le_u32(d, i))
}
fn unzlib(data: &[u8]) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    ZlibDecoder::new(data).read_to_end(&mut out)?;
    Ok(out)
}

/// One record/key block: 8-byte header, then plain or zlib-compressed bytes.
fn block_body(buf: &[u8]) -> io::Result<Vec<u8>> {
    if buf.len() < 8 {
        return Err(truncated());
    }
    match le_u32(buf, 0) {
        0 => Ok(buf[8..].to_vec()),
        2 => unzlib(&buf[8..]),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "LZO compression is not supported",
        )),
    }
}

/// MDict `Encrypted=2` obfuscates the key block info with a rolling XOR whose
/// key is derived from the block's adler32 field. Reverse-engineered scheme;
/// see readmdict's `_mdx_decrypt`.
fn mdx_decrypt(block: &[u8]) -> Vec<u8> {
    let mut out = block.to_vec();
    if out.len() <= 8 {
        return out;
    }
    let mut hasher = Ripemd128::new();
    hasher.update(&block[4..8]);
    hasher.update(0x3695u32.to_le_bytes());
    let key = hasher.finalize();
    let mut previous = 0x36u8;
    for (i, &b) in block[8..].iter().enumerate() {
        out[8 + i] = b.rotate_left(4) ^ previous ^ (i as u8) ^ key[i % key.len()];
        previous = b;
    }
    out
}
fn utf16le(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    String::from_utf16_lossy(&units)
}

/// Decode record/key bytes with the encoding declared in the container header.
/// `None` means the caller handles UTF-16 itself.
fn decode(bytes: &[u8], codec: Option<&'static Encoding>) -> String {
    match codec {
        Some(enc) => enc.decode(bytes).0.into_owned(),
        None => String::from_utf8_lossy(bytes).into_owned(),
    }
}

fn parse_header(text: &str) -> HashMap<String, String> {
    let b = text.as_bytes();
    let mut m = HashMap::new();
    let mut i = 0;
    while i < b.len() {
        while i < b.len() && !(b[i].is_ascii_alphanumeric() || b[i] == b'_') {
            i += 1;
        }
        let ks = i;
        while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
            i += 1;
        }
        if i + 1 < b.len() && b[i] == b'=' && b[i + 1] == b'"' {
            let key = &text[ks..i];
            i += 2;
            let vs = i;
            while i < b.len() && b[i] != b'"' {
                i += 1;
            }
            if !key.is_empty() {
                m.insert(key.to_string(), text[vs..i].to_string());
            }
            i += 1;
        }
    }
    m
}

/// Read one number whose width depends on the container version.
fn read_num(d: &[u8], p: &mut usize, width: usize) -> io::Result<u64> {
    let end = p
        .checked_add(width)
        .filter(|e| *e <= d.len())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "truncated container"))?;
    let v = if width == 8 {
        be_u64(d, *p)
    } else {
        be_u32(d, *p) as u64
    };
    *p = end;
    Ok(v)
}

struct RecordBlock {
    offset: usize,
    comp: usize,
    decomp: usize,
}

/// Decompressed key section: headwords, lookup order, record offsets, and the
/// lowercased forms used for filtering.
pub(crate) struct KeyIndex {
    pub(crate) words: Vec<String>,
    /// Entry ids sorted by headword, for `@@@LINK=` lookups.
    sorted: Vec<u32>,
    starts: Vec<u64>,
    ends: Vec<u64>,
    /// Lowercased headwords, computed once so filtering never allocates per word.
    lower: Vec<String>,
}

impl KeyIndex {
    fn find(&self, word: &str) -> Option<usize> {
        self.sorted
            .binary_search_by(|id| self.words[*id as usize].as_str().cmp(word))
            .ok()
            .map(|pos| self.sorted[pos] as usize)
    }
}

/// First character upper, the rest lower: one of the case shapes a headword is
/// likely to take.
pub(crate) fn title_case(word: &str) -> String {
    let mut chars = word.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars.as_str().to_lowercase().chars()).collect(),
        None => String::new(),
    }
}

/// Entry ids whose headword starts with `query` (case-insensitively), at most
/// `limit`, in headword order.
///
/// `sorted` is ordered case-sensitively, so each case variant of the query gets
/// its own binary search; the walk from that lower bound stops at the first
/// headword outside the prefix. Only at most `limit` matching rows are visited,
/// so the cost does not grow with the size of a common prefix.
fn prefix_ids(words: &[String], sorted: &[u32], query: &str, limit: usize) -> Vec<u32> {
    let query = query.trim();
    let lower = query.to_lowercase();
    if lower.is_empty() || limit == 0 {
        return Vec::new();
    }
    let mut forms = vec![lower.clone()];
    let title = title_case(&lower);
    let upper = query.to_uppercase();
    for form in [query, title.as_str(), upper.as_str()] {
        if !form.is_empty() && !forms.iter().any(|seen| seen == form) {
            forms.push(form.to_string());
        }
    }
    let mut out: Vec<u32> = Vec::with_capacity(limit);
    for form in &forms {
        let start = sorted.partition_point(|id| words[*id as usize].as_str() < form.as_str());
        for &id in &sorted[start..] {
            if !words[id as usize].to_lowercase().starts_with(&lower) {
                break;
            }
            if !out.contains(&id) {
                out.push(id);
                if out.len() == limit {
                    return out;
                }
            }
        }
    }
    out
}

/// Headword filter shared by paging, counting, and export. An empty query
/// matches everything, which keeps the browse list working after a search is
/// cleared. Regexes are case-insensitive to match the old substring behaviour.
enum WordMatcher {
    All,
    Substr(String),
    Re(regex::Regex),
}

impl WordMatcher {
    fn new(q: &str, regex: bool) -> Result<WordMatcher, String> {
        if q.is_empty() {
            return Ok(WordMatcher::All);
        }
        if regex {
            regex::RegexBuilder::new(q)
                .case_insensitive(true)
                .build()
                .map(WordMatcher::Re)
                .map_err(|e| format!("invalid regex: {e}"))
        } else {
            Ok(WordMatcher::Substr(q.to_lowercase()))
        }
    }

    /// Regexes see the original headword; running them on the lowercased copy
    /// would break character classes such as `[A-Z]`. Substring search keeps
    /// using the precomputed lowercase form so it stays allocation-free.
    fn hit(&self, word: &str, lower: &str) -> bool {
        match self {
            WordMatcher::All => true,
            WordMatcher::Substr(s) => lower.contains(s),
            WordMatcher::Re(re) => re.is_match(word),
        }
    }
}

/// Where the key section lives in the mapped file.
struct MdxLayout {
    width: usize,
    version2: bool,
    is_utf16: bool,
    /// `Encrypted=2`: the key block info is obfuscated.
    encrypt2: bool,
    kb_info_span: (usize, usize),
    kb_comp_span: (usize, usize),
}

/// Memory-mapped .mdx. Opening parses the header and the record-block table
/// only; the key section is decompressed on first use so a directory of
/// dictionaries stays cheap until one is actually browsed.
pub(crate) struct Mdx {
    map: Mmap,
    path: PathBuf,
    /// Length and mtime of the mapped file when it was opened; the key-index
    /// cache is only valid for exactly this version.
    file_meta: FileMeta,
    /// Cache slot name, filled when the index is first needed.
    slot: OnceLock<Option<String>>,
    codec: Option<&'static Encoding>,
    num_entries: u64,
    layout: MdxLayout,
    /// Sum of the decompressed record sizes, the last entry's end offset.
    record_total: u64,
    blocks: Vec<RecordBlock>,
    index: OnceLock<Result<KeyIndex, String>>,
}

/// The identity a cached key index is valid for.
#[derive(Clone, Copy, PartialEq, Eq)]
struct FileMeta {
    len: u64,
    secs: u64,
    nanos: u32,
}

impl Mdx {
    /// v1 key-info sizes exclude the NUL terminator; v2 sizes exclude it too but
    /// store one extra code unit after the text.
    fn term(&self) -> usize {
        if self.layout.version2 {
            1
        } else {
            0
        }
    }

    fn decompress(&self, b: &RecordBlock) -> io::Result<Vec<u8>> {
        let end = b
            .offset
            .checked_add(b.comp)
            .filter(|e| *e <= self.map.len())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "record block outside file"))?;
        let buf = &self.map[b.offset..end];
        block_body(buf)
    }

    fn raw(&self, start: usize, end: usize) -> io::Result<Vec<u8>> {
        let mut out = Vec::with_capacity(end.saturating_sub(start));
        let mut base = 0usize;
        for b in &self.blocks {
            let bend = base + b.decomp;
            if bend <= start {
                base = bend;
                continue;
            }
            if base >= end {
                break;
            }
            let block = self.decompress(b)?;
            let lo = start.saturating_sub(base);
            let hi = (end - base).min(block.len());
            if lo < hi {
                out.extend_from_slice(&block[lo..hi]);
            }
            base = bend;
        }
        Ok(out)
    }

    /// Load the key index from the on-disk cache, or build it and cache the
    /// result. Failures are cached too, so a damaged dictionary is not retried
    /// on every request.
    pub(crate) fn index(&self) -> Result<&KeyIndex, String> {
        self.index
            .get_or_init(|| match self.load_cache() {
                Some(index) => Ok(index),
                None => self
                    .build_index()
                    .map(|index| {
                        self.store_cache(&index);
                        index
                    })
                    .map_err(|e| e.to_string()),
            })
            .as_ref()
            .map_err(|e| e.clone())
    }

    /// Cache slot for this file: its canonical path, hashed. Filled on first
    /// use so startup does not canonicalize every dictionary.
    fn cache_slot(&self) -> Option<&str> {
        self.slot
            .get_or_init(|| {
                let canonical = fs::canonicalize(&self.path).ok()?;
                Some(cache::slot(&canonical))
            })
            .as_deref()
    }

    fn cache_path(&self) -> Option<PathBuf> {
        Some(cache::dir()?.join(self.cache_slot()?))
    }

    fn load_cache(&self) -> Option<KeyIndex> {
        let bytes = cache::load(&self.cache_path()?)?;
        decode_key_index(&bytes, self.file_meta)
    }

    fn store_cache(&self, index: &KeyIndex) {
        let Some(path) = self.cache_path() else {
            return;
        };
        cache::store(&path, &encode_key_index(index, self.file_meta));
    }

    fn build_index(&self) -> io::Result<KeyIndex> {
        let d: &[u8] = &self.map;
        let width = self.layout.width;
        let (info_off, info_len) = self.layout.kb_info_span;
        let kb_info_raw = &d[info_off..info_off + info_len];
        let kb_info = if self.layout.version2 {
            let block = if self.layout.encrypt2 {
                mdx_decrypt(kb_info_raw)
            } else {
                kb_info_raw.to_vec()
            };
            if block.len() < 8 {
                return Err(truncated());
            }
            unzlib(&block[8..])?
        } else {
            kb_info_raw.to_vec()
        };

        let mut comps: Vec<usize> = Vec::new();
        let mut i = 0;
        while i < kb_info.len() {
            let _n = read_num(&kb_info, &mut i, width)?;
            let head_size = if self.layout.version2 {
                let s = be_u16_at(&kb_info, i)?;
                i += 2;
                s
            } else {
                let s = *kb_info.get(i).ok_or_else(truncated)? as usize;
                i += 1;
                s
            };
            i += if self.layout.is_utf16 {
                (head_size + self.term()) * 2
            } else {
                head_size + self.term()
            };
            let tail_size = if self.layout.version2 {
                let s = be_u16_at(&kb_info, i)?;
                i += 2;
                s
            } else {
                let s = *kb_info.get(i).ok_or_else(truncated)? as usize;
                i += 1;
                s
            };
            i += if self.layout.is_utf16 {
                (tail_size + self.term()) * 2
            } else {
                tail_size + self.term()
            };
            let comp = read_num(&kb_info, &mut i, width)? as usize;
            let _decomp = read_num(&kb_info, &mut i, width)?;
            comps.push(comp);
        }

        let (kb_off, kb_len) = self.layout.kb_comp_span;
        let kb_comp = &d[kb_off..kb_off + kb_len];

        let mut keys: Vec<(u64, String)> = Vec::new();
        let mut off = 0;
        for comp in comps {
            let kind = le_u32_at(kb_comp, off)?;
            let end = off
                .checked_add(comp)
                .filter(|e| *e <= kb_comp.len())
                .ok_or_else(truncated)?;
            if end < off + 8 {
                return Err(truncated());
            }
            let body = &kb_comp[off + 8..end];
            let block = match kind {
                0 => body.to_vec(),
                2 => unzlib(body)?,
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "LZO compression is not supported",
                    ))
                }
            };
            let mut j = 0;
            while j < block.len() {
                let key_id = read_num(&block, &mut j, width)?;
                let start = j;
                let word;
                if self.layout.is_utf16 {
                    let mut k = j;
                    while k + 1 < block.len() && !(block[k] == 0 && block[k + 1] == 0) {
                        k += 2;
                    }
                    word = utf16le(&block[start..k]);
                    j = k + 2;
                } else {
                    let mut k = j;
                    while k < block.len() && block[k] != 0 {
                        k += 1;
                    }
                    word = decode(&block[start..k], self.codec);
                    j = k + 1;
                }
                keys.push((key_id, word));
            }
            off += comp;
        }

        let mut starts = Vec::with_capacity(keys.len());
        let mut ends = Vec::with_capacity(keys.len());
        for idx in 0..keys.len() {
            starts.push(keys[idx].0);
            ends.push(if idx + 1 < keys.len() {
                keys[idx + 1].0
            } else {
                self.record_total
            });
        }
        let words: Vec<String> = keys.into_iter().map(|(_, word)| word).collect();
        let mut sorted: Vec<u32> = (0..words.len() as u32).collect();
        sorted.sort_by(|a, b| words[*a as usize].cmp(&words[*b as usize]));
        let lower: Vec<String> = words.iter().map(|w| w.to_lowercase()).collect();
        Ok(KeyIndex {
            words,
            sorted,
            starts,
            ends,
            lower,
        })
    }

    fn text_at(&self, idx: usize, index: &KeyIndex) -> Result<Option<String>, String> {
        let (Some(start), Some(end)) = (index.starts.get(idx), index.ends.get(idx)) else {
            return Ok(None);
        };
        let raw = self
            .raw(*start as usize, *end as usize)
            .map_err(|e| format!("entry {idx}: {e}"))?;
        let text = if self.layout.is_utf16 {
            utf16le(&raw)
        } else {
            decode(&raw, self.codec)
        };
        Ok(Some(text.trim_end_matches('\0').to_string()))
    }

    /// Entry text with `@@@LINK=` redirects followed (bounded, cycle-safe).
    pub(crate) fn text(&self, id: u32) -> Result<Option<String>, String> {
        let Some(idx) = (id as usize).checked_sub(1) else {
            return Ok(None);
        };
        let index = self.index()?;
        let mut cur = idx;
        for _ in 0..16 {
            let Some(text) = self.text_at(cur, index)? else {
                return Ok(None);
            };
            let Some(target) = text.trim().strip_prefix("@@@LINK=") else {
                return Ok(Some(text));
            };
            let target = target.trim();
            match index.find(target) {
                Some(next) if next != cur => cur = next,
                _ => return Ok(Some(text)),
            }
        }
        self.text_at(idx, index)
    }

    pub(crate) fn word(&self, id: u32) -> Result<Option<&str>, String> {
        let index = self.index()?;
        Ok((id as usize)
            .checked_sub(1)
            .and_then(|i| index.words.get(i))
            .map(String::as_str))
    }

    /// Header-declared entry count until the key index exists, then the real one.
    pub(crate) fn count(&self) -> usize {
        match self.index.get() {
            Some(Ok(index)) => index.words.len(),
            _ => self.num_entries as usize,
        }
    }

    pub(crate) fn find(&self, word: &str) -> Option<u32> {
        let index = self.index().ok()?;
        index.find(word).map(|i| i as u32 + 1)
    }

    /// Headword and its 1-based id at a zero-based position. The id is what
    /// every other method takes, so callers never add one by hand.
    pub(crate) fn entry_at(&self, at: usize) -> Result<Option<(String, u32)>, String> {
        let index = self.index()?;
        Ok(index
            .words
            .get(at)
            .map(|word| (word.clone(), at as u32 + 1)))
    }

    /// Entries in the built key index. `count` answers from the header before
    /// the index exists; this always reads the real list.
    pub(crate) fn entry_count(&self) -> Result<usize, String> {
        Ok(self.index()?.words.len())
    }

    /// Headwords in key order. Reads better than `index().words` at call sites
    /// and keeps `KeyIndex` an implementation detail.
    pub(crate) fn words(&self) -> Result<&[String], String> {
        Ok(&self.index()?.words)
    }

    /// Headwords starting with `query`, at most `limit`, exact case variants
    /// included. Binary search only; this is the tool-facing search, never the
    /// linear page scan.
    pub(crate) fn search_prefix(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<(String, u32)>, String> {
        let index = self.index()?;
        Ok(prefix_ids(&index.words, &index.sorted, query, limit)
            .into_iter()
            .map(|id| (index.words[id as usize].clone(), id + 1))
            .collect())
    }

    /// One page of headwords matching `q`. `regex` switches from a plain
    /// lowercase substring to a case-insensitive regex.
    pub(crate) fn suggest_page(
        &self,
        q: &str,
        offset: usize,
        limit: usize,
        desc: bool,
        regex: bool,
    ) -> Result<(Vec<(String, u32)>, bool), String> {
        let index = self.index()?;
        let matcher = WordMatcher::new(q, regex)?;
        let (items, has_more) = if desc {
            self.page(index, (0..index.words.len()).rev(), &matcher, offset, limit)
        } else {
            self.page(index, 0..index.words.len(), &matcher, offset, limit)
        };
        Ok((items, has_more))
    }

    /// Total headwords matching `q`, for the "命中 N 条" status text. This scans
    /// the whole index; the page scan cannot report a total because it stops
    /// after one page.
    pub(crate) fn count_matches(&self, q: &str, regex: bool) -> Result<usize, String> {
        let index = self.index()?;
        let matcher = WordMatcher::new(q, regex)?;
        Ok(index
            .words
            .iter()
            .zip(&index.lower)
            .filter(|(w, lower)| matcher.hit(w, lower))
            .count())
    }

    /// Every matching entry id in list order, used by export. The ids are
    /// collected first so the export byte cap cannot hide the true hit count.
    pub(crate) fn matching_ids(
        &self,
        q: &str,
        desc: bool,
        regex: bool,
    ) -> Result<Vec<u32>, String> {
        let index = self.index()?;
        let matcher = WordMatcher::new(q, regex)?;
        let n = index.words.len();
        let mut ids = Vec::new();
        if desc {
            for i in (0..n).rev() {
                if matcher.hit(&index.words[i], &index.lower[i]) {
                    ids.push((i + 1) as u32);
                }
            }
        } else {
            for i in 0..n {
                if matcher.hit(&index.words[i], &index.lower[i]) {
                    ids.push((i + 1) as u32);
                }
            }
        }
        Ok(ids)
    }

    fn page(
        &self,
        index: &KeyIndex,
        idxs: impl Iterator<Item = usize>,
        matcher: &WordMatcher,
        offset: usize,
        limit: usize,
    ) -> (Vec<(String, u32)>, bool) {
        let mut items = Vec::with_capacity(limit);
        let mut skipped = 0;
        let mut has_more = false;
        for i in idxs {
            if !matcher.hit(&index.words[i], &index.lower[i]) {
                continue;
            }
            if skipped < offset {
                skipped += 1;
                continue;
            }
            if items.len() < limit {
                items.push((index.words[i].clone(), (i + 1) as u32));
            } else {
                has_more = true;
                break;
            }
        }
        (items, has_more)
    }

    /// Jump bar anchors at exactly `requested` evenly spaced positions: the
    /// first is entry 0, the last is the final entry, the rest are equidistant.
    pub(crate) fn anchors(&self, requested: usize) -> Result<Vec<(String, usize)>, String> {
        let words = &self.index()?.words;
        let n = words.len();
        if n == 0 {
            return Ok(Vec::new());
        }
        let count = requested.clamp(2, 64).min(n);
        let mut out = Vec::with_capacity(count);
        for at in anchor_positions(n, count) {
            let label = words[at]
                .chars()
                .next()
                .map(String::from)
                .unwrap_or_default();
            out.push((label, at));
        }
        Ok(out)
    }
}

/// Jump bar anchors: exactly `count` positions through the headword list, first
/// at index 0 and last at the final entry.
fn anchor_positions(n: usize, count: usize) -> impl Iterator<Item = usize> {
    let count = count.max(1);
    (0..count).map(move |i| {
        if count <= 1 {
            0
        } else {
            i * (n - 1) / (count - 1)
        }
    })
}

/// Open an .mdx container: header and record-block table only. The key section
/// is left compressed until `index()` is called.
pub(crate) fn open(path: &Path) -> io::Result<Mdx> {
    let file = File::open(path)?;
    let map = unsafe { Mmap::map(&file)? };
    let d: &[u8] = &map;
    if d.len() < 8 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "file too small"));
    }
    let hlen = be_u32(&d, 0) as usize;
    if hlen < 2 || 4 + hlen > d.len() {
        return Err(truncated());
    }
    let header = utf16le(&d[4..4 + hlen]);
    let h = parse_header(&header);
    let encoding = h.get("Encoding").cloned().unwrap_or_else(|| "UTF-8".into());
    let version: f32 = h
        .get("GeneratedByEngineVersion")
        .and_then(|s| s.parse().ok())
        .unwrap_or(2.0);
    let width = if version >= 2.0 { 8 } else { 4 };
    // 0 = plain, 1 = passcode-protected key numbers, 2 = obfuscated key block
    // info, 3 = both. Only the bit-2 scheme is reversible without a passcode.
    let encrypt = match h.get("Encrypted").map(String::as_str).unwrap_or("No") {
        "Yes" => 1,
        "No" | "" => 0,
        other => other.parse::<u32>().unwrap_or(0),
    };
    if encrypt & 1 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "dictionary is passcode-protected (Encrypted=1/3), which is not supported",
        ));
    }

    let mut p = 4 + hlen;
    // Both 1.2 and 2.0 containers carry an adler32 of the header text here.
    if version >= 1.2 {
        p += 4;
    }

    // --- key section
    need(&d, p, 4 * width + 4)?;
    let _num_key_blocks = read_num(&d, &mut p, width)?;
    let num_entries = read_num(&d, &mut p, width)?;
    if version >= 2.0 {
        let _kb_info_decomp = read_num(&d, &mut p, width)?;
    }
    let kb_info_size = read_num(&d, &mut p, width)? as usize;
    let kb_size = read_num(&d, &mut p, width)? as usize;
    if version >= 2.0 {
        p += 4; // adler32 of the five numbers
    }
    let _key_end = p
        .checked_add(kb_info_size)
        .and_then(|v| v.checked_add(kb_size))
        .filter(|e| *e <= d.len())
        .ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "key section lies outside the file")
        })?;
    let kb_info_span = (p, kb_info_size);
    p += kb_info_size;
    let kb_comp_span = (p, kb_size);
    p += kb_size;

    let is_utf16 = encoding.eq_ignore_ascii_case("UTF-16");
    let codec = if is_utf16 {
        None
    } else {
        Encoding::for_label(encoding.as_bytes())
    };

    // --- record section
    need(&d, p, 4 * width)?;
    let num_record_blocks = read_num(&d, &mut p, width)?;
    let _num_entries2 = read_num(&d, &mut p, width)?;
    let _rb_info_size = read_num(&d, &mut p, width)?;
    let _rb_size = read_num(&d, &mut p, width)?;
    // The block directory sits between here and the first record block.
    let data_start = num_record_blocks
        .checked_mul(2 * width as u64)
        .and_then(|n| usize::try_from(n).ok())
        .and_then(|n| p.checked_add(n))
        .filter(|e| *e <= d.len())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "record block table lies outside the file",
            )
        })?;
    let mut info: Vec<(usize, usize)> = Vec::new();
    for _ in 0..num_record_blocks {
        let comp = read_num(&d, &mut p, width)? as usize;
        let decomp = read_num(&d, &mut p, width)? as usize;
        info.push((comp, decomp));
    }

    let mut blocks = Vec::with_capacity(info.len());
    let mut offset = data_start;
    for (comp, decomp) in info {
        blocks.push(RecordBlock {
            offset,
            comp,
            decomp,
        });
        offset += comp;
    }
    let total: u64 = blocks.iter().map(|b| b.decomp as u64).sum();

    let meta = file.metadata()?;
    let modified = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok());
    let file_meta = FileMeta {
        len: meta.len(),
        secs: modified.map(|d| d.as_secs()).unwrap_or(0),
        nanos: modified.map(|d| d.subsec_nanos()).unwrap_or(0),
    };

    Ok(Mdx {
        map,
        path: path.to_path_buf(),
        file_meta,
        slot: OnceLock::new(),
        codec,
        num_entries,
        layout: MdxLayout {
            width,
            version2: version >= 2.0,
            is_utf16,
            encrypt2: encrypt & 2 != 0,
            kb_info_span,
            kb_comp_span,
        },
        record_total: total,
        blocks,
        index: OnceLock::new(),
    })
}

// ---------------------------------------------------------------- key cache

const CACHE_MAGIC: &[u8; 8] = b"DIVIKEY\0";
const CACHE_VERSION: u32 = 2;

/// One serialized `KeyIndex`: header, the headwords, the offset arrays, the
/// lookup order, then a checksum over everything before it. The lowercased
/// copy is derived data, so it is rebuilt on load instead of stored; that
/// halves the file for scripts with little case folding.
fn encode_key_index(index: &KeyIndex, meta: FileMeta) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(CACHE_MAGIC);
    out.extend_from_slice(&CACHE_VERSION.to_le_bytes());
    out.extend_from_slice(&meta.len.to_le_bytes());
    out.extend_from_slice(&meta.secs.to_le_bytes());
    out.extend_from_slice(&meta.nanos.to_le_bytes());
    out.extend_from_slice(&(index.words.len() as u32).to_le_bytes());
    for word in &index.words {
        out.extend_from_slice(&(word.len() as u32).to_le_bytes());
        out.extend_from_slice(word.as_bytes());
    }
    for start in &index.starts {
        out.extend_from_slice(&start.to_le_bytes());
    }
    for end in &index.ends {
        out.extend_from_slice(&end.to_le_bytes());
    }
    for id in &index.sorted {
        out.extend_from_slice(&id.to_le_bytes());
    }
    let checksum = cache::fnv1a(&out);
    out.extend_from_slice(&checksum.to_le_bytes());
    out
}

/// Bounds-checked reader over a cache entry.
struct Cursor<'a> {
    d: &'a [u8],
    at: usize,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.at.checked_add(n)?;
        let slice = self.d.get(self.at..end)?;
        self.at = end;
        Some(slice)
    }

    fn u32(&mut self) -> Option<u32> {
        self.take(4)?.try_into().ok().map(u32::from_le_bytes)
    }

    fn u64(&mut self) -> Option<u64> {
        self.take(8)?.try_into().ok().map(u64::from_le_bytes)
    }

    fn string(&mut self) -> Option<String> {
        let len = self.u32()? as usize;
        String::from_utf8(self.take(len)?.to_vec()).ok()
    }
}

/// `None` for a truncated, damaged, or out-of-date entry. The caller rebuilds.
fn decode_key_index(bytes: &[u8], meta: FileMeta) -> Option<KeyIndex> {
    let split = bytes.len().checked_sub(8)?;
    let (body, checksum) = bytes.split_at(split);
    let checksum = u64::from_le_bytes(checksum.try_into().ok()?);
    if checksum != cache::fnv1a(body) {
        return None;
    }
    let mut c = Cursor { d: body, at: 0 };
    if c.take(8)? != &CACHE_MAGIC[..] || c.u32()? != CACHE_VERSION {
        return None;
    }
    if c.u64()? != meta.len || c.u64()? != meta.secs || c.u32()? != meta.nanos {
        return None;
    }
    let count = c.u32()? as usize;
    // 4 bytes of headword length plus the three fixed-width arrays.
    if count.checked_mul(24)?.checked_add(c.at)? > body.len() {
        return None;
    }
    let words = (0..count).map(|_| c.string()).collect::<Option<Vec<String>>>()?;
    let lower: Vec<String> = words.iter().map(|w| w.to_lowercase()).collect();
    let mut starts = Vec::with_capacity(count);
    for _ in 0..count {
        starts.push(c.u64()?);
    }
    let mut ends = Vec::with_capacity(count);
    for _ in 0..count {
        ends.push(c.u64()?);
    }
    let mut sorted = Vec::with_capacity(count);
    for _ in 0..count {
        sorted.push(c.u32()?);
    }
    if c.at != body.len() {
        return None;
    }
    Some(KeyIndex {
        words,
        sorted,
        starts,
        ends,
        lower,
    })
}

// ---------------------------------------------------------------- MDD reader

/// One compressed record block inside an .mdd: file offset + sizes.
struct MddBlock {
    offset: u64,
    comp: usize,
    decomp: usize,
}

/// .mdd resource archive: keys are UTF-16 paths ("\dir\file.ext"), records are
/// raw file bytes. Index only; blocks are decompressed on demand.
pub(crate) struct Mdd {
    path: PathBuf,
    blocks: Vec<MddBlock>,
    files: HashMap<String, (usize, usize)>,
}

impl Mdd {
    fn read_block(&self, f: &mut File, b: &MddBlock) -> io::Result<Vec<u8>> {
        f.seek(SeekFrom::Start(b.offset))?;
        let mut buf = vec![0u8; b.comp];
        f.read_exact(&mut buf)?;
        block_body(&buf)
    }

    pub(crate) fn read(&self, start: usize, end: usize) -> io::Result<Vec<u8>> {
        let mut f = File::open(&self.path)?;
        let mut out = Vec::with_capacity(end.saturating_sub(start));
        let mut base = 0usize;
        for b in &self.blocks {
            let bend = base + b.decomp;
            if bend <= start {
                base = bend;
                continue;
            }
            if base >= end {
                break;
            }
            let block = self.read_block(&mut f, b)?;
            let lo = start.saturating_sub(base);
            let hi = (end - base).min(block.len());
            if lo < hi {
                out.extend_from_slice(&block[lo..hi]);
            }
            base = bend;
        }
        Ok(out)
    }
}

fn read_exact_at(f: &mut File, n: usize) -> io::Result<Vec<u8>> {
    let mut buf = vec![0u8; n];
    f.read_exact(&mut buf)?;
    Ok(buf)
}

fn read_fnum(f: &mut File, width: usize) -> io::Result<u64> {
    let raw = read_exact_at(f, width)?;
    Ok(if width == 8 {
        be_u64(&raw, 0)
    } else {
        be_u32(&raw, 0) as u64
    })
}

/// MDD keys use `\dir\file.ext`, URLs use `/dir/file.ext`; compare case-insensitively.
pub(crate) fn norm_res(path: &str) -> String {
    path.trim_start_matches(['/', '\\'])
        .replace('\\', "/")
        .to_ascii_lowercase()
}

fn load_mdd(path: &Path) -> io::Result<Mdd> {
    let mut f = File::open(path)?;
    let hlen = be_u32(&read_exact_at(&mut f, 4)?, 0) as usize;
    let header = utf16le(&read_exact_at(&mut f, hlen)?);
    let h = parse_header(&header);
    let version: f32 = h
        .get("GeneratedByEngineVersion")
        .and_then(|s| s.parse().ok())
        .unwrap_or(2.0);
    let width = if version >= 2.0 { 8 } else { 4 };
    let term = if version >= 2.0 { 1 } else { 0 };
    let encrypt = match h.get("Encrypted").map(String::as_str).unwrap_or("No") {
        "Yes" => 1,
        "No" | "" => 0,
        other => other.parse::<u32>().unwrap_or(0),
    };
    if encrypt & 1 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "passcode-protected (Encrypted=1/3)",
        ));
    }

    if version >= 1.2 {
        read_exact_at(&mut f, 4)?; // adler32 of the header text
    }
    let num_key_blocks = read_fnum(&mut f, width)?;
    read_fnum(&mut f, width)?; // number of entries
    if version >= 2.0 {
        read_fnum(&mut f, width)?; // decompressed size of key block info
    }
    let kb_info_size = read_fnum(&mut f, width)? as usize;
    let kb_size = read_fnum(&mut f, width)? as usize;
    if version >= 2.0 {
        read_exact_at(&mut f, 4)?; // adler32 of the five numbers
    }

    let mut kb_info = read_exact_at(&mut f, kb_info_size)?;
    if version >= 2.0 {
        if encrypt & 2 != 0 {
            kb_info = mdx_decrypt(&kb_info);
        }
        if kb_info.len() < 8 {
            return Err(truncated());
        }
        kb_info = unzlib(&kb_info[8..])?;
    }

    let mut sizes: Vec<(usize, usize)> = Vec::with_capacity(num_key_blocks as usize);
    let mut i = 0;
    while i < kb_info.len() {
        read_num(&kb_info, &mut i, width)?; // entries in this key block
        let hs = if version >= 2.0 {
            let s = be_u16_at(&kb_info, i)?;
            i += 2;
            s
        } else {
            let s = *kb_info.get(i).ok_or_else(truncated)? as usize;
            i += 1;
            s
        };
        i += (hs + term) * 2;
        let ts = if version >= 2.0 {
            let s = be_u16_at(&kb_info, i)?;
            i += 2;
            s
        } else {
            let s = *kb_info.get(i).ok_or_else(truncated)? as usize;
            i += 1;
            s
        };
        i += (ts + term) * 2;
        let comp = read_num(&kb_info, &mut i, width)? as usize;
        let decomp = read_num(&kb_info, &mut i, width)? as usize;
        sizes.push((comp, decomp));
    }

    let kb = read_exact_at(&mut f, kb_size)?;
    let mut keys: Vec<(usize, String)> = Vec::new();
    let mut off = 0;
    for (comp, _) in &sizes {
        let kind = le_u32_at(&kb, off)?;
        let end = off
            .checked_add(*comp)
            .filter(|e| *e <= kb.len())
            .ok_or_else(truncated)?;
        if end < off + 8 {
            return Err(truncated());
        }
        let body = &kb[off + 8..end];
        let block = match kind {
            0 => body.to_vec(),
            2 => unzlib(body)?,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "LZO compression is not supported",
                ))
            }
        };
        let mut j = 0;
        while j < block.len() {
            let key_id = read_num(&block, &mut j, width)? as usize;
            let start = j;
            let mut k = j;
            while k + 1 < block.len() && !(block[k] == 0 && block[k + 1] == 0) {
                k += 2;
            }
            // MDD keys are always UTF-16LE, whatever the header claims.
            keys.push((key_id, norm_res(&utf16le(&block[start..k]))));
            j = k + 2;
        }
        off += comp;
    }

    // --- record section: block directory first, then a lazy offset list.
    let num_record_blocks = read_fnum(&mut f, width)?;
    read_fnum(&mut f, width)?; // number of entries
    read_fnum(&mut f, width)?; // size of record block info
    read_fnum(&mut f, width)?; // size of record blocks
    let mut pairs: Vec<(usize, usize)> = Vec::with_capacity(num_record_blocks as usize);
    for _ in 0..num_record_blocks {
        let comp = read_fnum(&mut f, width)? as usize;
        let decomp = read_fnum(&mut f, width)? as usize;
        pairs.push((comp, decomp));
    }
    let mut offset = f.stream_position()?;
    let mut blocks = Vec::with_capacity(pairs.len());
    for (comp, decomp) in pairs {
        blocks.push(MddBlock {
            offset,
            comp,
            decomp,
        });
        offset += comp as u64;
    }

    keys.sort_by_key(|(start, _)| *start);
    let total: usize = blocks.iter().map(|b| b.decomp).sum();
    let mut files = HashMap::with_capacity(keys.len());
    for idx in 0..keys.len() {
        let (start, ref name) = keys[idx];
        let end = if idx + 1 < keys.len() {
            keys[idx + 1].0
        } else {
            total
        };
        if start < end {
            files.entry(name.clone()).or_insert((start, end));
        }
    }

    Ok(Mdd {
        path: path.to_path_buf(),
        blocks,
        files,
    })
}

/// `dict.mdx` owns `dict.mdd` plus optional `dict.1.mdd`, `dict.2.mdd`, ...
fn mdd_candidates(p: &Path) -> Vec<PathBuf> {
    let dir = match p.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => Path::new("."),
    };
    let stem = match p.file_stem() {
        Some(s) => s.to_string_lossy().to_lowercase(),
        None => return Vec::new(),
    };
    let (mut plain, mut numbered) = (None, Vec::new());
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            let lower = name.to_lowercase();
            let Some(base) = lower.strip_suffix(".mdd") else {
                continue;
            };
            if base == stem {
                plain = Some(path);
            } else if let Some(rest) = base.strip_prefix(&format!("{stem}.")) {
                if let Ok(n) = rest.parse::<u64>() {
                    numbered.push((n, path));
                }
            }
        }
    }
    numbered.sort_by_key(|(n, _)| *n);
    let mut out = Vec::new();
    if let Some(p) = plain {
        out.push(p);
    }
    out.extend(numbered.into_iter().map(|(_, p)| p));
    out
}

struct Resource {
    mdd: usize,
    start: usize,
    end: usize,
}

/// A dictionary's .mdd archives, indexed on first resource request.
pub(crate) struct Resources {
    mdds: Vec<Mdd>,
    map: HashMap<String, Resource>,
}

impl Resources {
    /// Resource bytes by normalized path; `None` means no archive has the key.
    pub(crate) fn read(&self, key: &str) -> Option<io::Result<Vec<u8>>> {
        let res = self.map.get(key)?;
        Some(self.mdds[res.mdd].read(res.start, res.end))
    }
}

pub(crate) fn load_resources(mdx: &Path) -> Resources {
    let mut mdds = Vec::new();
    let mut map = HashMap::new();
    for path in mdd_candidates(mdx) {
        match load_mdd(&path) {
            Ok(mdd) => {
                let idx = mdds.len();
                for (key, (start, end)) in &mdd.files {
                    map.entry(key.clone()).or_insert(Resource {
                        mdd: idx,
                        start: *start,
                        end: *end,
                    });
                }
                mdds.push(mdd);
            }
            Err(e) => eprintln!("divi: skipping {}: {e}", path.display()),
        }
    }
    Resources { mdds, map }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index(words: &[&str]) -> (Vec<String>, Vec<u32>) {
        let words: Vec<String> = words.iter().map(|w| w.to_string()).collect();
        let mut sorted: Vec<u32> = (0..words.len() as u32).collect();
        sorted.sort_by(|a, b| words[*a as usize].cmp(&words[*b as usize]));
        (words, sorted)
    }

    fn names(words: &[String], ids: &[u32]) -> Vec<String> {
        ids.iter().map(|id| words[*id as usize].clone()).collect()
    }

    #[test]
    fn prefix_search_finds_case_variants() {
        let (words, sorted) = index(&[
            "Dutch oven",
            "Dutch",
            "dutch",
            "dutchess",
            "Dutch angle",
            "abc",
            "dutchy",
        ]);
        let got = prefix_ids(&words, &sorted, "Dutch", 10);
        let mut got = names(&words, &got);
        got.sort();
        assert_eq!(
            got,
            vec![
                "Dutch",
                "Dutch angle",
                "Dutch oven",
                "dutch",
                "dutchess",
                "dutchy"
            ]
        );
    }

    #[test]
    fn prefix_search_is_not_a_substring_scan() {
        let (words, sorted) = index(&["Dutch oven", "dutch", "abc"]);
        assert!(prefix_ids(&words, &sorted, "utch", 10).is_empty());
        assert!(prefix_ids(&words, &sorted, "ab", 10) == vec![2]);
    }

    #[test]
    fn prefix_search_honours_limit_and_empty_query() {
        let (words, sorted) = index(&["aa", "ab", "ac", "ad"]);
        assert_eq!(prefix_ids(&words, &sorted, "a", 2).len(), 2);
        assert_eq!(prefix_ids(&words, &sorted, "a", 10).len(), 4);
        assert!(prefix_ids(&words, &sorted, "  ", 10).is_empty());
        assert!(prefix_ids(&words, &sorted, "a", 0).is_empty());
    }

    #[test]
    fn prefix_search_dedups_overlapping_case_ranges() {
        // The four case forms overlap; each id must appear once.
        let (words, sorted) = index(&["DUTCH", "dutch", "Dutch"]);
        let got = names(&words, &prefix_ids(&words, &sorted, "dutch", 10));
        assert_eq!(got.len(), 3);
        let mut unique = got.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), 3);
    }

    fn selected(q: &str, regex: bool) -> Vec<&'static str> {
        let words = ["人在旅途", "人生如短梦", "长短句", "人短"];
        let m = WordMatcher::new(q, regex).expect("matcher");
        words
            .iter()
            .copied()
            .filter(|w| m.hit(w, &w.to_lowercase()))
            .collect()
    }

    #[test]
    fn regex_only_when_asked() {
        assert!(selected("人.+?短", false).is_empty());
        assert_eq!(selected("人.+?短", true), vec!["人生如短梦"]);
        assert_eq!(selected("人短", false), vec!["人短"]);
        assert_eq!(selected("人短", true), vec!["人短"]);
    }

    #[test]
    fn empty_query_matches_everything() {
        assert_eq!(selected("", false).len(), 4);
        assert_eq!(selected("", true).len(), 4);
    }

    #[test]
    fn invalid_regex_is_an_error_not_a_silent_miss() {
        assert!(WordMatcher::new("人.+?短(", true).is_err());
    }

    #[test]
    fn regex_is_case_insensitive() {
        let m = WordMatcher::new("^ab", true).expect("matcher");
        assert!(m.hit("abc", "abc"));
    }

    #[test]
    fn regex_does_not_run_on_the_lowercased_copy() {
        // `(?-i)` turns the builder's case-insensitivity back off, so this only
        // matches when the original headword reaches the regex engine.
        let m = WordMatcher::new("(?-i)^[A-Z]", true).expect("matcher");
        assert!(m.hit("Alpha", "alpha"));
        assert!(!m.hit("alpha", "alpha"));
    }

    fn sample_index() -> KeyIndex {
        let words: Vec<String> = ["Alpha", "beta", "Gamma"].iter().map(|w| w.to_string()).collect();
        let lower: Vec<String> = words.iter().map(|w| w.to_lowercase()).collect();
        let sorted = vec![0u32, 2, 1];
        KeyIndex {
            words,
            sorted,
            starts: vec![100, 200, 300],
            ends: vec![150, 250, 400],
            lower,
        }
    }

    const SAMPLE_META: FileMeta = FileMeta {
        len: 4242,
        secs: 1_700_000_000,
        nanos: 7,
    };

    #[test]
    fn key_cache_round_trips() {
        let index = sample_index();
        let bytes = encode_key_index(&index, SAMPLE_META);
        let back = decode_key_index(&bytes, SAMPLE_META).expect("valid entry");
        assert_eq!(back.words, index.words);
        assert_eq!(back.lower, index.lower);
        assert_eq!(back.sorted, index.sorted);
        assert_eq!(back.starts, index.starts);
        assert_eq!(back.ends, index.ends);
    }

    #[test]
    fn key_cache_rejects_a_different_file() {
        let bytes = encode_key_index(&sample_index(), SAMPLE_META);
        let other = FileMeta {
            len: SAMPLE_META.len + 1,
            ..SAMPLE_META
        };
        assert!(decode_key_index(&bytes, other).is_none());
    }

    #[test]
    fn key_cache_rejects_damage() {
        let bytes = encode_key_index(&sample_index(), SAMPLE_META);
        for at in [0, bytes.len() / 2, bytes.len() - 1] {
            let mut damaged = bytes.clone();
            damaged[at] ^= 0xff;
            assert!(decode_key_index(&damaged, SAMPLE_META).is_none(), "byte {at}");
        }
        assert!(decode_key_index(&bytes[..bytes.len() - 3], SAMPLE_META).is_none());
    }
}
