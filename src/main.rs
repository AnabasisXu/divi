//! prev — single-file MDict (.mdx) viewer.
//!
//! `prev dictionary.mdx` serves the dictionary's headwords and entries over
//! HTTP so they can be read in a browser (or behind a reverse proxy).
//!
//! Everything is in this one binary: the MDX v2 reader, the embedded web UI,
//! and the HTTP/WebSocket server.

mod ai;
mod aitools;
mod log;
mod mdict;
mod plan;
mod reverse;
mod text;

use actix_web::http::StatusCode;
use actix_web::web::Bytes;
use actix_web::{get, post, web, App, HttpRequest, HttpResponse, HttpServer, Responder};
use actix_ws::Message;
use ai::{AiConfig, AiError};
use aitools::{Citation, GlossIndex};
use futures_util::StreamExt;
use mdict::{load_resources, norm_res, open, Mdx, Resources};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use tokio::sync::{broadcast, mpsc, Semaphore};

const INDEX_HTML: &str = include_str!("static/index.html");
const ITEM_HTML: &str = include_str!("static/item.html");
const SITE_CSS: &str = include_str!("static/site.css");
const UTILS_JS: &str = include_str!("static/utils.js");

// Public mount prefix, e.g. "/mdx-preview"; empty means site root.
static BASE: OnceLock<String> = OnceLock::new();
fn base() -> &'static str {
    BASE.get().map(String::as_str).unwrap_or("")
}
/// The one place that defines the dictionary-scoped URL shape. `dict_base`
/// builds `{base}/api/d/{id}/{kind}/` and `dict_from_referer` reads the same
/// segment back, so the two cannot drift apart.
const DICT_SEGMENT: &str = "/api/d/";

fn dict_base(base: &str, id: usize, kind: &str) -> String {
    format!("{base}{DICT_SEGMENT}{id}/{kind}/")
}

/// Accept both `/mdx-preview` and `mdx-preview/`; `/` and `""` mean site root.
fn normalize_base(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        format!("/{trimmed}")
    }
}

// ---------------------------------------------------------------- web layer

struct Dict {
    id: usize,
    /// File name without extension, shown in the picker and status bar.
    name: String,
    path: PathBuf,
    mdx: Mdx,
    /// .mdd archives, indexed on first resource request.
    resources: OnceLock<Resources>,
    /// Body inverted index, built on the first gloss search; `None` means the
    /// postings would exceed the memory budget or the build failed.
    gloss: OnceLock<Option<GlossIndex>>,
    /// Identity of the files behind `id`. Resource URLs carry only the runtime
    /// dictionary index, so this is what tells the browser's cache that the
    /// dictionary occupying that index has been replaced.
    fingerprint: String,
}

/// One resource body plus the headers the HTTP layer should send.
struct ResourceBody {
    bytes: Vec<u8>,
    mime: &'static str,
    cache: &'static str,
    /// Validator for the .mdd copy; `None` for hot-reload overrides, which are
    /// already `no-store` and come from disk on every request.
    etag: Option<String>,
}

/// Result of resolving `/api/d/N/res/<rel>`: a body, a miss, or a read failure.
enum ResourceLookup {
    Found(ResourceBody),
    Missing,
    Failed(String),
}

impl Dict {
    fn new(id: usize, path: PathBuf, mdx: Mdx) -> Dict {
        let name = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.to_string_lossy().into_owned());
        let fingerprint = dict_fingerprint(&path);
        Dict {
            id,
            name,
            path,
            mdx,
            resources: OnceLock::new(),
            gloss: OnceLock::new(),
            fingerprint,
        }
    }

    fn resources(&self) -> &Resources {
        self.resources.get_or_init(|| load_resources(&self.path))
    }

    /// Whole-body index for `search_glosses`, built once on first use. `None`
    /// records a dictionary too large for the postings budget, so later calls
    /// do not retry the build.
    fn gloss(&self) -> Option<&GlossIndex> {
        self.gloss.get_or_init(|| GlossIndex::build(self)).as_ref()
    }

    /// Resolve a resource path once: normalize, prefer a disk CSS/JS override,
    /// then fall back to the .mdd archives.
    fn resource(&self, rel: &str) -> ResourceLookup {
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
                etag: Some(resource_etag(&self.fingerprint, &key)),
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

/// Headwords per `suggest_words` page; the client pages by this step.
const PAGE_SIZE: usize = 20;

/// Extensions whose edits take effect without a restart: they are served from
/// disk when present and their save triggers a reload broadcast. One list, so
/// the server and the watcher cannot disagree about what is hot.
const HOT_EXTENSIONS: [&str; 2] = ["css", "js"];

fn is_hot_reloadable(path: &Path) -> bool {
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

/// Whether `If-None-Match` covers `etag`. Weak comparison (RFC 9110 §13.1.2)
/// ignores `W/` prefixes, and the header may carry a list or `*`.
fn etag_list_matches(list: &str, etag: &str) -> bool {
    let want = opaque_tag(etag);
    list.split(',').any(|candidate| {
        let candidate = candidate.trim();
        candidate == "*" || opaque_tag(candidate) == want
    })
}

fn opaque_tag(tag: &str) -> &str {
    tag.trim().strip_prefix("W/").unwrap_or(tag.trim())
}

fn if_none_match(req: &HttpRequest, etag: &str) -> bool {
    req.headers()
        .get("if-none-match")
        .and_then(|value| value.to_str().ok())
        .map(|list| etag_list_matches(list, etag))
        .unwrap_or(false)
}

fn rand_index(n: usize) -> usize {
    if n == 0 {
        return 0;
    }
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() ^ (d.subsec_nanos() as u64))
        .unwrap_or(0);
    (seed % n as u64) as usize
}

struct AppState {
    /// Shared so a handler can move one dictionary onto the blocking pool while
    /// the async worker keeps serving other requests.
    dicts: Vec<Arc<Dict>>,
    tx: broadcast::Sender<String>,
    /// Ceiling on in-flight conversations. An abandoned request keeps a
    /// blocking thread until the provider timeout, so the count is capped
    /// rather than queued.
    ai_slots: Arc<Semaphore>,
    /// Loaded once from --ai-config or the default file, then overridden by
    /// PREV_AI_* environment variables.
    ai_config: Option<AiConfig>,
}

/// The shell page is base-agnostic: links are relative and the mount prefix is
/// injected once as `PREVIEW_MOUNT`, so no string rewriting of the assets.
fn render_shell() -> String {
    INDEX_HTML.replace("{{MOUNT}}", base())
}

#[get("/")]
async fn index_page() -> impl Responder {
    HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .insert_header(("Cache-Control", "no-store"))
        .body(render_shell())
}

/// The app always lives under `base`; a bare `/` only redirects there.
#[get("/")]
async fn root_redirect() -> impl Responder {
    HttpResponse::Found()
        .insert_header(("Location", format!("{}/", base())))
        .finish()
}

fn routes(cfg: &mut web::ServiceConfig) {
    cfg.service(index_page)
        .service(ai_chat)
        .service(parser)
        .service(item)
        .service(lookup)
        .service(export)
        .service(res_file)
        .service(dist)
        .service(favicon)
        .service(ws);
}

fn root(cfg: &mut web::ServiceConfig) {
    let b = base();
    if b.is_empty() {
        return;
    }
    cfg.service(root_redirect);
    // The scope covers `{base}/…` only, so `{base}` itself would 404. Send the
    // bare prefix to its trailing-slash form instead of failing.
    cfg.route(b, web::get().to(base_redirect));
}

/// Redirect `{base}` to `{base}/`, the form every relative link resolves from.
async fn base_redirect() -> impl Responder {
    HttpResponse::Found()
        .insert_header(("Location", format!("{}/", base())))
        .finish()
}

fn render_item(dict: &Dict, title: &str, body_html: &str) -> String {
    let res_base = dict_base(base(), dict.id, "res");
    let item_base = dict_base(base(), dict.id, "item");
    let body = rewrite_links(dict, &item_base, &res_base, body_html);
    ITEM_HTML
        .replace("{res}", &res_base)
        .replace("{title}", title)
        .replace("{attributes}", &body)
}

/// Rewrite MDict pseudo-schemes in entry HTML: `entry://word` becomes a link to
/// the target entry (when the headword exists), `sound://file` a resource link.
fn rewrite_links(dict: &Dict, item_base: &str, res_base: &str, body: &str) -> String {
    rewrite_links_with(item_base, res_base, body, |word| entry_id(dict, word))
}

/// `resolve` maps a decoded headword to its id; split out so the rewriter can be
/// tested without a container.
fn rewrite_links_with<F>(
    item_base: &str,
    res_base: &str,
    body: &str,
    resolve: F,
) -> String
where
    F: Fn(&str) -> Option<u32>,
{
    let mut out = String::with_capacity(body.len());
    let mut copied = 0usize;
    let mut search = 0usize;
    while let Some(pos) = next_pseudo_link(body, search) {
        let entry = body[pos..].starts_with("entry://");
        let Some(quote_pos) = body[..pos].rfind(['"', '\'']) else {
            break;
        };
        let quote = body.as_bytes()[quote_pos] as char;
        let attr = attr_name_before(body, quote_pos);
        let allowed = if entry {
            attr.eq_ignore_ascii_case("href")
        } else {
            attr.eq_ignore_ascii_case("src") || attr.eq_ignore_ascii_case("href")
        };
        // Only a value that *is* the scheme is rewritten; "…?u=entry://x" is
        // not a link and rewriting it would corrupt the attribute.
        if !allowed || !body[..quote_pos].trim_end().ends_with('=') {
            search = pos + 1;
            continue;
        }
        let Some(end_rel) = body[pos..].find(quote) else {
            break;
        };
        let end = pos + end_rel;
        let value = &body[pos..end];
        let scheme = if entry { "entry://" } else { "sound://" };
        // The value must be exactly the scheme, starting right after the quote;
        // "?u=entry://x" is not a link.
        if pos != quote_pos + 1 || !value.starts_with(scheme) {
            search = end + 1;
            continue;
        }
        let target = if entry {
            let word = &value[scheme.len()..];
            let word = word.split('#').next().unwrap_or(word);
            let word = percent_encoding::percent_decode_str(word).decode_utf8_lossy();
            resolve(word.trim()).map(|id| format!("{item_base}{id}"))
        } else {
            Some(format!("{res_base}{}", encode_res_path(&value[scheme.len()..])))
        };
        if let Some(url) = target {
            out.push_str(&body[copied..quote_pos + 1]);
            out.push_str(&url);
            copied = end;
        }
        search = end + 1;
    }
    out.push_str(&body[copied..]);
    out
}

/// Attribute name immediately before the opening quote of a value.
fn attr_name_before(body: &str, quote_pos: usize) -> &str {
    let mut at = quote_pos;
    let bytes = body.as_bytes();
    while at > 0 && bytes[at - 1].is_ascii_whitespace() {
        at -= 1;
    }
    if at > 0 && bytes[at - 1] == b'=' {
        at -= 1;
    }
    while at > 0 && bytes[at - 1].is_ascii_whitespace() {
        at -= 1;
    }
    let end = at;
    while at > 0
        && (bytes[at - 1].is_ascii_alphanumeric()
            || bytes[at - 1] == b'-'
            || bytes[at - 1] == b'_'
            || bytes[at - 1] == b':')
    {
        at -= 1;
    }
    &body[at..end]
}

fn encode_res_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for c in path.chars() {
        match c {
            ' ' => out.push_str("%20"),
            '#' => out.push_str("%23"),
            '?' => out.push_str("%3F"),
            '%' => out.push_str("%25"),
            _ => out.push(c),
        }
    }
    out
}

fn next_pseudo_link(body: &str, from: usize) -> Option<usize> {
    let hay = &body[from..];
    let a = hay.find("entry://").map(|i| from + i);
    let b = hay.find("sound://").map(|i| from + i);
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        (None, None) => None,
    }
}

fn entry_id(dict: &Dict, word: &str) -> Option<u32> {
    if word.is_empty() {
        return None;
    }
    dict.mdx.find(word)
}

fn unknown_dict() -> HttpResponse {
    HttpResponse::NotFound().body("unknown dictionary")
}

fn index_error(e: String) -> HttpResponse {
    HttpResponse::InternalServerError().body(format!("INDEX_ERROR: {e}"))
}

#[get("/api/parser")]
async fn parser(state: web::Data<AppState>) -> impl Responder {
    let dicts: Vec<Value> = state
        .dicts
        .iter()
        .map(|d| {
            json!({
                "id": d.id,
                "name": d.name,
                "count": d.mdx.count(),
                "path": d.path.to_string_lossy(),
            })
        })
        .collect();
    HttpResponse::Ok().json(json!({"dicts": dicts}))
}

/// Rendering an entry can build that dictionary's key index (headword title,
/// `@@@LINK` resolution, `entry://` rewriting), which takes hundreds of
/// milliseconds on a million-headword file. Run it on the blocking pool so the
/// async worker stays free for other requests.
#[get("/api/d/{dict}/item/{k_id}")]
async fn item(path: web::Path<(usize, u32)>, state: web::Data<AppState>) -> impl Responder {
    let (d, k_id) = path.into_inner();
    let Some(dict) = state.dicts.get(d).cloned() else {
        return unknown_dict();
    };
    let rendered = web::block(move || match dict.mdx.text(k_id) {
        Ok(Some(text)) => {
            let title = dict.mdx.word(k_id).ok().flatten().unwrap_or("");
            Ok(Some(render_item(&dict, title, &text)))
        }
        Ok(None) => Ok(None),
        Err(e) => Err(e),
    })
    .await;
    match rendered {
        Ok(Ok(Some(body))) => HttpResponse::Ok()
            .content_type("text/html; charset=utf-8")
            .insert_header(("Cache-Control", "no-store"))
            .body(body),
        Ok(Ok(None)) => HttpResponse::NotFound().body("404"),
        Ok(Err(e)) => index_error(e),
        Err(e) => index_error(e.to_string()),
    }
}

#[get("/api/d/{dict}/lookup/{word}")]
async fn lookup(path: web::Path<(usize, String)>, state: web::Data<AppState>) -> impl Responder {
    let (d, word) = path.into_inner();
    let Some(dict) = state.dicts.get(d).cloned() else {
        return unknown_dict();
    };
    let found = web::block(move || dict.mdx.suggest_page(&word, 0, PAGE_SIZE, false, false)).await;
    match found {
        Ok(Ok((hits, has_more))) => {
            HttpResponse::Ok().json(json!({"items": hits, "has_more": has_more}))
        }
        Ok(Err(e)) => index_error(e),
        Err(e) => index_error(e.to_string()),
    }
}

/// Export ceiling. A full dictionary can be hundreds of MB of decompressed
/// entries; stopping at 32 MB keeps one download from pinning the process.
const EXPORT_MAX_BYTES: usize = 32 * 1024 * 1024;

const EXPORT_CSS: &str = "\
body{font-family:\"Segoe UI\",\"Microsoft YaHei\",system-ui,sans-serif;line-height:1.6;\
max-width:52em;margin:2em auto;padding:0 1em;color:#1f2328}\
h1{font-size:1.3em;border-bottom:1px solid #cbd3dd;padding-bottom:.4em}\
.meta{color:#6b7280;font-size:.9em}\
.entry{border-bottom:1px solid #e3e8ee;padding:.8em 0}\
.entry h2{font-size:1.1em;margin:0 0 .4em}\
.entry img{max-width:100%}\
.err{color:#b42318}";

/// `GET /api/export?dict=0|union&q=…&regex=0|1&desc=0|1`
///
/// Downloads every matching entry as one self-contained HTML file. Built on the
/// blocking pool because it decompresses each matched record.
#[get("/api/export")]
async fn export(
    query: web::Query<std::collections::HashMap<String, String>>,
    state: web::Data<AppState>,
) -> impl Responder {
    let q = query.get("q").cloned().unwrap_or_default();
    let regex = query.get("regex").map(|v| v == "1").unwrap_or(false);
    let desc = query.get("desc").map(|v| v == "1").unwrap_or(false);
    let source = query.get("dict").cloned().unwrap_or_default();
    let (dicts, label) = if source == "union" {
        (state.dicts.clone(), "联合查词".to_string())
    } else {
        let Some(dict) = source
            .parse::<usize>()
            .ok()
            .and_then(|i| state.dicts.get(i))
            .cloned()
        else {
            return unknown_dict();
        };
        (vec![dict.clone()], dict.name.clone())
    };
    if dicts.is_empty() {
        return unknown_dict();
    }
    let name = label.clone();
    let text = q.clone();
    let built = web::block(move || build_export(&dicts, &label, &text, regex, desc)).await;
    match built {
        Ok(Ok((html, hits, _))) => {
            let filename = export_filename(&name, &q, hits);
            let disposition = format!(
                "attachment; filename=\"prev-export.html\"; filename*=UTF-8''{}",
                percent_encoding::utf8_percent_encode(
                    &filename,
                    percent_encoding::NON_ALPHANUMERIC
                )
            );
            HttpResponse::Ok()
                .content_type("text/html; charset=utf-8")
                .insert_header(("Content-Disposition", disposition))
                .insert_header(("Cache-Control", "no-store"))
                .body(html)
        }
        Ok(Err(e)) => HttpResponse::InternalServerError().body(format!("EXPORT_ERROR: {e}")),
        Err(e) => HttpResponse::InternalServerError().body(format!("EXPORT_ERROR: {e}")),
    }
}

/// Build the standalone snapshot. Ids are collected before writing so the byte
/// cap only truncates the file, never the reported hit total.
fn build_export(
    dicts: &[Arc<Dict>],
    label: &str,
    q: &str,
    regex: bool,
    desc: bool,
) -> Result<(String, usize, bool), String> {
    let mut groups: Vec<(&Arc<Dict>, Vec<u32>)> = Vec::with_capacity(dicts.len());
    let mut hits = 0usize;
    for dict in dicts {
        let ids = dict.mdx.matching_ids(q, regex, desc)?;
        hits += ids.len();
        groups.push((dict, ids));
    }
    let mode = if regex { "正则" } else { "子串" };
    let raw_shown = if q.is_empty() {
        "全部词条".to_string()
    } else {
        q.to_string()
    };
    let shown = escape_html(&raw_shown);
    let mut html = String::new();
    html.push_str("<!DOCTYPE html>\n<html lang=\"zh\"><head><meta charset=\"utf-8\"><title>");
    html.push_str(&escape_html(&format!("{label} · {raw_shown}")));
    html.push_str("</title><style>");
    html.push_str(EXPORT_CSS);
    html.push_str("</style></head><body>\n<h1>");
    html.push_str(&escape_html(&format!("{label} · 命中 {hits} 条")));
    html.push_str("</h1>\n<p class=\"meta\">查询：");
    html.push_str(&shown);
    html.push_str(&format!("（{mode}）</p>\n"));
    let mut written = 0usize;
    let mut truncated = false;
    'outer: for (dict, ids) in groups {
        for id in ids {
            if html.len() >= EXPORT_MAX_BYTES {
                truncated = true;
                break 'outer;
            }
            let word = dict.mdx.word(id).ok().flatten().unwrap_or("").to_string();
            let body = match dict.mdx.text(id) {
                Ok(Some(text)) => text,
                Ok(None) => String::new(),
                Err(e) => format!("<p class=\"err\">读取失败：{}</p>", escape_html(&e)),
            };
            html.push_str("<div class=\"entry\"><h2>");
            html.push_str(&escape_html(&word));
            html.push_str("</h2><div class=\"body\">");
            html.push_str(&body);
            html.push_str("</div></div>\n");
            written += 1;
        }
    }
    if truncated {
        html.push_str(&format!(
            "<p class=\"meta\">导出达到 32 MB 上限，仅包含前 {written} 条（共 {hits} 条）。</p>\n"
        ));
    }
    html.push_str("</body></html>\n");
    Ok((html, hits, truncated))
}

fn export_filename(label: &str, q: &str, hits: usize) -> String {
    let mut term: String = if q.is_empty() {
        "全部词条".to_string()
    } else {
        q.to_string()
    };
    term = term
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                c
            }
        })
        .take(40)
        .collect();
    let label: String = label.chars().take(40).collect();
    format!("{label}-{term}-{hits}.html")
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn serve_resource(req: &HttpRequest, dict: &Dict, rel: &str) -> HttpResponse {
    match dict.resource(rel) {
        ResourceLookup::Found(body) => {
            if let Some(tag) = body.etag.as_deref() {
                if if_none_match(req, tag) {
                    return HttpResponse::NotModified()
                        .insert_header(("ETag", tag.to_owned()))
                        .insert_header(("Cache-Control", body.cache))
                        .finish();
                }
            }
            let mut resp = HttpResponse::Ok();
            resp.content_type(body.mime)
                .insert_header(("Cache-Control", body.cache));
            if let Some(tag) = body.etag {
                resp.insert_header(("ETag", tag));
            }
            resp.body(body.bytes)
        }
        ResourceLookup::Missing => HttpResponse::NotFound().body("NOT_FOUND"),
        ResourceLookup::Failed(e) => HttpResponse::InternalServerError().body(e),
    }
}

#[get("/api/d/{dict}/res/{path:.*}")]
async fn res_file(
    path: web::Path<(usize, String)>,
    req: HttpRequest,
    state: web::Data<AppState>,
) -> impl Responder {
    let (d, rel) = path.into_inner();
    let Some(dict) = state.dicts.get(d) else {
        return unknown_dict();
    };
    serve_resource(&req, dict, &rel)
}

/// Entries also reference resources with root-absolute paths (`/img.png`),
/// which carry no dictionary. Try the referring entry's dictionary first, then
/// every dictionary in load order.
async fn fallback(req: HttpRequest, state: web::Data<AppState>) -> impl Responder {
    let decoded = percent_encoding::percent_decode_str(req.path()).decode_utf8_lossy();
    let mut rel = decoded.as_ref();
    if rel.ends_with("/favicon.ico") || rel == "/favicon.ico" {
        return HttpResponse::NoContent().finish();
    }
    if !base().is_empty() {
        if let Some(rest) = rel.strip_prefix(base()) {
            rel = rest;
        }
    }
    if rel.is_empty() || rel.contains("..") {
        return HttpResponse::NotFound().body("NOT_FOUND");
    }
    let referer = req
        .headers()
        .get("referer")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if let Some(dict) = dict_from_referer(referer).and_then(|d| state.dicts.get(d)) {
        let resp = serve_resource(&req, dict, rel);
        if resp.status() != StatusCode::NOT_FOUND {
            return resp;
        }
    }
    for dict in &state.dicts {
        let resp = serve_resource(&req, dict, rel);
        if resp.status() != StatusCode::NOT_FOUND {
            return resp;
        }
    }
    HttpResponse::NotFound().body("NOT_FOUND")
}

/// Pull the dictionary id out of `{base}/api/d/<n>/...` in a Referer URL. It
/// reads the same segment `dict_base` writes, so a change to the route shape
/// cannot leave the two sides disagreeing.
fn dict_from_referer(referer: &str) -> Option<usize> {
    let at = referer.find(DICT_SEGMENT)? + DICT_SEGMENT.len();
    let digits: String = referer[at..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

// ---------------------------------------------------------------- ai chat

/// Provider calls allowed at once, one conversation each. Also the number of
/// blocking threads an abandoned conversation can pin until the timeout.
const AI_SLOTS: usize = 8;
/// The first provider call owns its own timeout and retry; this wrapper only
/// covers a task that never reports, so it derives from the provider budget.
/// Frozen request limits: eight turns, two thousand characters each.
const MAX_CHAT_MESSAGES: usize = 8;
const MAX_TURN_CHARS: usize = 2000;

/// One client turn. Tool messages are not part of the client protocol.
struct Turn {
    role: &'static str,
    content: String,
}

struct ChatInput {
    turns: Vec<Turn>,
    active: Option<aitools::ActiveRef>,
}

/// What the blocking chat task sends to the response stream.
enum ChatMsg {
    /// The first provider call returned; the handler may open the stream.
    Ready,
    Tool(Value),
    Delta(String),
    Citation(Citation),
    Done(Value),
    Fail {
        error: AiError,
        partial: bool,
    },
}

fn sse_event(name: &str, data: Value) -> Bytes {
    Bytes::from(format!("event: {name}\ndata: {data}\n\n"))
}

fn sse_response<S>(stream: S) -> HttpResponse
where
    S: futures_util::Stream<Item = Result<Bytes, actix_web::Error>> + 'static,
{
    HttpResponse::Ok()
        .content_type("text/event-stream; charset=utf-8")
        .insert_header(("Cache-Control", "no-store"))
        .insert_header(("X-Accel-Buffering", "no"))
        .streaming(stream)
}

/// A reply that is only an error event: no bytes were written before it.
fn error_only_response(error: AiError) -> HttpResponse {
    let events = vec![Ok::<Bytes, actix_web::Error>(sse_event(
        "error",
        json!({"message": error.message(), "partial": false}),
    ))];
    sse_response(futures_util::stream::iter(events))
}

/// Validate the frozen request shape. Only user and assistant turns are
/// accepted; a client cannot smuggle tool results into the context.
fn parse_chat(body: &Value) -> Result<ChatInput, String> {
    let messages = body
        .get("messages")
        .and_then(Value::as_array)
        .ok_or("messages must be an array")?;
    if messages.is_empty() || messages.len() > MAX_CHAT_MESSAGES {
        return Err(format!(
            "messages must contain 1 to {MAX_CHAT_MESSAGES} turns"
        ));
    }
    let mut turns = Vec::with_capacity(messages.len());
    for (at, message) in messages.iter().enumerate() {
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .ok_or("every message needs a role")?;
        let role = match role {
            "user" => "user",
            "assistant" => "assistant",
            _ => return Err("role must be user or assistant".to_string()),
        };
        let content = message
            .get("content")
            .and_then(Value::as_str)
            .ok_or("every message needs text content")?;
        if content.chars().count() > MAX_TURN_CHARS {
            return Err(format!(
                "each message is limited to {MAX_TURN_CHARS} characters"
            ));
        }
        if at + 1 == messages.len() && (role != "user" || content.trim().is_empty()) {
            return Err("the last message must be a non-empty user turn".to_string());
        }
        turns.push(Turn {
            role,
            content: content.trim().to_string(),
        });
    }
    Ok(ChatInput {
        turns,
        active: parse_active(body.get("active")),
    })
}

/// `active` is an id pair only; the body itself always comes from the server.
fn parse_active(value: Option<&Value>) -> Option<aitools::ActiveRef> {
    let value = value?;
    let dict = usize::try_from(value.get("dict")?.as_u64()?).ok()?;
    let k_id = u32::try_from(value.get("k_id")?.as_u64()?).ok()?;
    Some(aitools::ActiveRef { dict, k_id })
}

/// System prompt plus the last eight client turns. Tool results from earlier
/// rounds are never replayed from the client.
fn chat_messages(dicts: &[Arc<Dict>], input: &ChatInput) -> Vec<Value> {
    let mut messages = Vec::with_capacity(input.turns.len() + 1);
    messages.push(json!({
        "role": "system",
        "content": aitools::system_prompt(dicts, input.active.as_ref()),
    }));
    let start = input.turns.len().saturating_sub(MAX_CHAT_MESSAGES);
    for turn in &input.turns[start..] {
        messages.push(json!({"role": turn.role, "content": turn.content}));
    }
    messages
}

/// Tool call arguments go back to the provider as the string it sent.
fn tool_arguments(args: &Value) -> String {
    match args {
        Value::Null => "{}".to_string(),
        other => other.to_string(),
    }
}

/// Send each cited entry once, in first-seen order.
fn send_citations(citations: &[Citation], tx: &mpsc::UnboundedSender<ChatMsg>) -> bool {
    let mut seen: Vec<(usize, u32)> = Vec::new();
    for citation in citations {
        if seen.contains(&(citation.dict, citation.k_id)) {
            continue;
        }
        seen.push((citation.dict, citation.k_id));
        if tx
            .send(ChatMsg::Citation(Citation {
                dict: citation.dict,
                k_id: citation.k_id,
                word: citation.word.clone(),
                name: citation.name.clone(),
            }))
            .is_err()
        {
            return false;
        }
    }
    true
}

fn send(tx: &mpsc::UnboundedSender<ChatMsg>, msg: ChatMsg) -> bool {
    tx.send(msg).is_ok()
}

/// Blocking chat loop: the first round must call a tool, later rounds are the
/// model's own correction loop, and the answer streams once it stops asking.
/// Bounded so a confused model cannot burn the provider budget.
const MAX_TOOL_ROUNDS: usize = 4;

fn run_chat(
    cfg: AiConfig,
    dicts: &[Arc<Dict>],
    input: ChatInput,
    tx: mpsc::UnboundedSender<ChatMsg>,
) {
    let started = std::time::Instant::now();
    log::begin_request();
    log::event("request", json!({
        "question": input.turns.last().map(|turn| turn.content.clone()).unwrap_or_default(),
        "turns": input.turns.len(),
        "model": cfg.model.clone(),
        "dicts": dicts
            .iter()
            .map(|dict| json!({"id": dict.id, "name": dict.name, "entries": dict.mdx.count()}))
            .collect::<Vec<_>>(),
    }));
    let tools = aitools::schemas(dicts);
    let mut messages = chat_messages(dicts, &input);
    let mut rounds = 0usize;
    let mut executed = 0usize;
    let mut citations: Vec<Citation> = Vec::new();
    let mut missed: Vec<String> = Vec::new();
    let mut ttft_ms: Option<u64> = None;
    let mut ready = false;

    loop {
        // Round one must call a tool: answering from memory is the failure this
        // loop exists to prevent. After that `auto` lets the model decide when
        // it has enough, so a correction round can also end in an answer.
        let choice = if rounds == 0 { "required" } else { "auto" };
        let call_started = std::time::Instant::now();
        let reply = match ai::chat_mode(&cfg, &messages, &tools, choice) {
            Ok(reply) => reply,
            Err(error) => {
                log::event("fail", json!({
                    "phase": "chat",
                    "round": rounds,
                    "error": error.message(),
                }));
                let _ = send(
                    &tx,
                    ChatMsg::Fail {
                        error,
                        partial: false,
                    },
                );
                return;
            }
        };
        rounds += 1;
        log::event("chat", json!({
            "round": rounds,
            "choice": choice,
            "calls": reply.tool_calls.len(),
            "ms": call_started.elapsed().as_millis() as u64,
        }));

        // Nothing has been written yet: the handler uses this to pick a status
        // code for an unreachable provider and to start the stream otherwise.
        if !ready {
            if !send(&tx, ChatMsg::Ready) {
                return;
            }
            ready = true;
        }

        if reply.tool_calls.is_empty() {
            // This round already holds the answer; no streaming call needed.
            if !reply.content.is_empty() {
                if executed > 0 {
                    // A draft from a tool round arrives complete. Hand it back
                    // as context and let the streaming turn speak it, so the
                    // reader sees text appear instead of one blob.
                    messages.push(json!({"role": "assistant", "content": reply.content}));
                    break;
                }
                if ttft_ms.is_none() {
                    ttft_ms = Some(started.elapsed().as_millis() as u64);
                }
                if !send(&tx, ChatMsg::Delta(reply.content.clone())) {
                    return;
                }
            }
            let _ = send_citations(&citations, &tx);
            let total_ms = started.elapsed().as_millis() as u64;
            log::event("answer", json!({
                "text": reply.content,
                "citations": citations_json(&citations),
                "ttft_ms": ttft_ms.unwrap_or(total_ms),
                "total_ms": total_ms,
                "rounds": rounds,
                "tools": executed,
            }));
            let _ = send(&tx, ChatMsg::Done(json!({
                "rounds": rounds,
                "tool_calls": executed,
                "ttft_ms": ttft_ms.unwrap_or(total_ms),
                "total_ms": total_ms,
            })));
            return;
        }

        let budget = aitools::MAX_TOOL_CALLS.saturating_sub(executed);
        let calls: Vec<&ai::ToolCall> = reply.tool_calls.iter().take(budget).collect();
        if calls.is_empty() {
            break;
        }
        let assistant_calls: Vec<Value> = calls
            .iter()
            .map(|call| {
                json!({
                    "id": call.id,
                    "type": "function",
                    "function": {"name": call.name, "arguments": tool_arguments(&call.args)},
                })
            })
            .collect();
        messages.push(json!({
            "role": "assistant",
            "content": "",
            "tool_calls": assistant_calls,
        }));

        // Reads are milliseconds each and independent, so run them together but
        // append the results in call order.
        let outcomes = std::thread::scope(|scope| {
            let handles: Vec<_> = calls
                .iter()
                .map(|call| {
                    scope.spawn(move || {
                        let took = std::time::Instant::now();
                        let outcome = aitools::execute(dicts, call);
                        (outcome, took.elapsed())
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| {
                    handle.join().unwrap_or_else(|_| {
                        (
                            aitools::Outcome::error("tool failed"),
                            std::time::Duration::ZERO,
                        )
                    })
                })
                .collect::<Vec<_>>()
        });

        let mut searched = false;
        let mut hit = false;
        let mut recap: Vec<String> = Vec::new();
        for (call, (outcome, took)) in calls.iter().zip(outcomes) {
            recap.push(format!(
                "{} → {}",
                call_term(&call.args).unwrap_or_else(|| call.name.clone()),
                outcome.summary
            ));
            if matches!(
                call.name.as_str(),
                "search_glosses" | "search_words" | "search_entries" | "lookup_concept" | "lookup_word" | "get_entry" | "reverse_lookup"
            ) {
                searched = true;
                if outcome.found() {
                    hit = true;
                } else if let Some(term) = call_term(&call.args) {
                    if !missed.contains(&term) {
                        missed.push(term);
                    }
                }
            }
            let status = if outcome.ok { "ok" } else { "error" };
            let digest = item_digest(&outcome);
            log::event("tool", json!({
                "round": rounds,
                "name": call.name,
                "status": status,
                "ms": took.as_millis() as u64,
                "args": call.args,
                "summary": outcome.summary.clone(),
                "total": digest["total"].clone(),
                "offset": digest["offset"].clone(),
                "has_more": digest["has_more"].clone(),
                "indexed": digest["indexed"].clone(),
                "items": digest["items"].clone(),
            }));
            if !send(
                &tx,
                ChatMsg::Tool(json!({
                    "name": call.name,
                    "args": call.args,
                    "status": status,
                    "summary": outcome.summary,
                })),
            ) {
                return;
            }
            messages.push(json!({
                "role": "tool",
                "tool_call_id": call.id,
                "content": outcome.result.to_string(),
            }));
            citations.extend(outcome.citations);
        }
        executed += calls.len();
        let more = searched && rounds < MAX_TOOL_ROUNDS && executed < aitools::MAX_TOOL_CALLS;
        log::event("round", json!({
            "round": rounds,
            "executed": executed,
            "searched": searched,
            "hit": hit,
            "more": more,
            "missed": &missed,
            "recap": &recap,
        }));
        if !more {
            break;
        }
        // Hand the round back as a short recap. A dead term has to be replaced,
        // a broad hit has to be narrowed, and repeating the same query is a
        // wasted round: all three are cheaper to say than to rediscover.
        let hint = if searched && !hit {
            format!(
                "上一轮检索全部 0 条：{}。换一个更短或同义的关键词，不要重复这些词。",
                missed.join("、")
            )
        } else {
            format!(
                "上一轮：{}。若最贴切的词头还没出现，不要重复同样的检索：给 search_glosses 加 also 收窄，或用 reverse_lookup 把概念分组求交。",
                recap.iter().take(4).cloned().collect::<Vec<_>>().join("；")
            )
        };
        messages.push(json!({"role": "user", "content": hint}));
    }

    // Final turn: the tool rounds are over. Say so explicitly, because a model
    // that still wants a tool otherwise writes the call markup into the answer.
    messages.push(json!({
        "role": "user",
        "content": "工具调用已结束。现在只用自然语言回答，不要再调用工具，也不要输出任何工具标记。",
    }));

    let mut streamed = false;
    let mut answer = String::new();
    let result = ai::chat_stream(&cfg, &messages, &json!([]), &mut |chunk| {
        if ttft_ms.is_none() {
            ttft_ms = Some(started.elapsed().as_millis() as u64);
        }
        streamed = true;
        answer.push_str(chunk);
        let _ = tx.send(ChatMsg::Delta(chunk.to_string()));
    });

    // Citations follow the text stream, as in the frozen event order.
    let mut seen: Vec<(usize, u32)> = Vec::new();
    let mut cited: Vec<Value> = Vec::new();
    for citation in citations {
        if seen.contains(&(citation.dict, citation.k_id)) {
            continue;
        }
        seen.push((citation.dict, citation.k_id));
        cited.push(json!({
            "dict": citation.dict,
            "k_id": citation.k_id,
            "word": &citation.word,
            "name": &citation.name,
        }));
        let _ = tx.send(ChatMsg::Citation(citation));
    }

    let total_ms = started.elapsed().as_millis() as u64;
    match result {
        Ok(_) => {
            log::event("answer", json!({
                "text": answer,
                "citations": cited,
                "ttft_ms": ttft_ms.unwrap_or(total_ms),
                "total_ms": total_ms,
                "rounds": rounds + 1,
                "tools": executed,
            }));
            let _ = send(&tx, ChatMsg::Done(json!({
                "rounds": rounds + 1,
                "tool_calls": executed,
                "ttft_ms": ttft_ms.unwrap_or(total_ms),
                "total_ms": total_ms,
            })));
        }
        Err(error) => {
            log::event("fail", json!({
                "phase": "stream",
                "rounds": rounds,
                "tools": executed,
                "ms": total_ms,
                "error": error.message(),
                "partial": streamed,
            }));
            let _ = send(&tx, ChatMsg::Fail {
                error,
                partial: streamed,
            });
        }
    }
}

/// The search term a tool call used, for the retry hint.
fn call_term(args: &Value) -> Option<String> {
    for key in ["text", "query", "concept", "word", "headword_prefix", "q"] {
        if let Some(value) = args.get(key).and_then(Value::as_str) {
            let value = value.trim();
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

/// The part of a tool result worth logging: totals plus the head of the hit
/// list with stable ids. Kept to 20 rows so an eval can compute where a target
/// ranked without guessing from a prose summary.
fn item_digest(outcome: &aitools::Outcome) -> Value {
    let data = &outcome.result["data"];
    let offset = data.get("offset").and_then(Value::as_u64).unwrap_or(0);
    let items: Vec<Value> = data
        .get("items")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .take(20)
                .enumerate()
                .filter_map(|(at, row)| {
                    let k_id = row.get("k_id").and_then(Value::as_u64)?;
                    Some(json!({
                        "k_id": k_id,
                        "word": row.get("word").and_then(Value::as_str).unwrap_or(""),
                        "dict": row.get("dict").and_then(Value::as_u64),
                        "rank": offset + at as u64 + 1,
                    }))
                })
                .collect()
        })
        .unwrap_or_default();
    json!({
        "total": data.get("total").cloned().unwrap_or(Value::Null),
        "offset": offset,
        "has_more": data.get("has_more").cloned().unwrap_or(Value::Null),
        "indexed": data.get("indexed").cloned().unwrap_or(Value::Null),
        "items": items,
    })
}

/// Citations in the shape the log stores, before the SSE event consumes them.
fn citations_json(citations: &[Citation]) -> Vec<Value> {
    citations
        .iter()
        .map(|citation| {
            json!({
                "dict": citation.dict,
                "k_id": citation.k_id,
                "word": &citation.word,
                "name": &citation.name,
            })
        })
        .collect()
}
fn render_chat_msg(msg: ChatMsg) -> Bytes {
    match msg {
        ChatMsg::Tool(payload) => sse_event("tool", payload),
        ChatMsg::Delta(text) => sse_event("delta", json!({"text": text})),
        ChatMsg::Citation(citation) => sse_event("citation", json!({
            "dict": citation.dict,
            "k_id": citation.k_id,
            "word": citation.word,
            "name": citation.name,
        })),
        ChatMsg::Done(payload) => sse_event("done", payload),
        ChatMsg::Fail { error, partial } => sse_event(
            "error",
            json!({"message": error.message(), "partial": partial}),
        ),
        ChatMsg::Ready => sse_event("status", json!({"phase": "thinking"})),
    }
}

/// The first provider call already finished, so the stream opens with the phase
/// notice; the events from the tool round follow it.
fn chat_response(rx: mpsc::UnboundedReceiver<ChatMsg>) -> HttpResponse {
    let stream = futures_util::stream::unfold((rx, true), |(mut rx, first)| async move {
        if first {
            return Some((
                Ok::<Bytes, actix_web::Error>(sse_event(
                    "status",
                    json!({"phase": "thinking"}),
                )),
                (rx, false),
            ));
        }
        let msg = rx.recv().await?;
        Some((Ok::<Bytes, actix_web::Error>(render_chat_msg(msg)), (rx, false)))
    });
    sse_response(stream)
}

/// Chat with the loaded dictionaries: provider tools read entries, the server
/// owns the context and citations. An answer without tools costs one call; a
/// tool round costs two, the second one streamed.
#[post("/api/ai/chat")]
async fn ai_chat(body: web::Json<Value>, state: web::Data<AppState>) -> HttpResponse {
    let input = match parse_chat(&body) {
        Ok(input) => input,
        Err(message) => {
            return HttpResponse::BadRequest().json(json!({"error": message}));
        }
    };
    let cfg = match state.ai_config.clone() {
        Some(cfg) => cfg,
        None => {
            return HttpResponse::ServiceUnavailable()
                .json(json!({"error": AiError::NotConfigured.message()}));
        }
    };
    // One permit per conversation. An abandoned session can pin its blocking
    // thread for two provider timeouts, so the count is capped, not queued.
    let Ok(permit) = state.ai_slots.clone().try_acquire_owned() else {
        return HttpResponse::TooManyRequests().json(json!({"error": "too many ai requests"}));
    };

    let (tx, mut rx) = mpsc::unbounded_channel();
    let dicts = state.dicts.clone();
    // `web::block` starts the blocking closure at once. The permit lives in the
    // closure, so it is released when the conversation really ends.
    let _ = web::block(move || {
        let _permit = permit;
        run_chat(cfg, &dicts, input, tx);
    });

    // Nothing has been written yet, so the first message still decides between
    // a status code (provider unreachable) and a stream.
    let first = match actix_web::rt::time::timeout(ai::first_msg_wait(), rx.recv()).await {
        Ok(Some(msg)) => msg,
        Ok(None) => {
            return HttpResponse::InternalServerError().json(json!({"error": "ai task failed"}));
        }
        Err(_) => return error_only_response(AiError::Timeout),
    };
    match first {
        ChatMsg::Ready => chat_response(rx),
        ChatMsg::Fail { error, .. } if error.unreachable() => {
            HttpResponse::BadGateway().json(json!({"error": error.message()}))
        }
        ChatMsg::Fail { error, .. } => error_only_response(error),
        _ => HttpResponse::InternalServerError().json(json!({"error": "ai task failed"})),
    }
}

#[get("/dist/{path:.*}")]
async fn dist(path: web::Path<String>) -> impl Responder {
    match path.into_inner().as_str() {
        "site.css" => HttpResponse::Ok()
            .content_type("text/css; charset=utf-8")
            .insert_header(("Cache-Control", "no-store"))
            .body(SITE_CSS),
        "utils.js" => HttpResponse::Ok()
            .content_type("application/javascript; charset=utf-8")
            .insert_header(("Cache-Control", "no-store"))
            .body(UTILS_JS),
        _ => HttpResponse::NotFound().body("FILE_NOT_FOUND"),
    }
}

#[get("/favicon.ico")]
async fn favicon() -> impl Responder {
    HttpResponse::NoContent().finish()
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

#[get("/api/v1/ws/")]
async fn ws(
    req: HttpRequest,
    body: web::Payload,
    state: web::Data<AppState>,
) -> actix_web::Result<HttpResponse> {
    // WebSockets bypass CORS, so without this any website could read the whole
    // dictionary through this endpoint.
    if !origin_allowed(&req) {
        return Ok(HttpResponse::Forbidden().body("cross-origin websocket rejected"));
    }
    let (response, session, msg_stream) = actix_ws::handle(&req, body)?;
    let mut rx = state.tx.subscribe();
    let state2 = state.clone();
    let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();

    // Forward broadcasts until the peer goes away; without the stop signal this
    // task would park on the broadcast forever and hold the connection open, so
    // the server could not shut down gracefully while a tab was still attached.
    let mut out = session.clone();
    actix_web::rt::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut stop_rx => break,
                msg = rx.recv() => match msg {
                    Ok(msg) => {
                        if out.text(msg).await.is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                },
            }
        }
    });

    actix_web::rt::spawn(async move {
        let mut stream = msg_stream;
        while let Some(Ok(msg)) = stream.next().await {
            if let Message::Close(_) = msg {
                break;
            }
            if let Message::Text(text) = msg {
                if let Ok(req) = serde_json::from_str::<Value>(&text) {
                    let id = req.get("id").cloned().unwrap_or(Value::Null);
                    let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");
                    let params = req.get("params").cloned().unwrap_or(json!([]));
                    // -1 asks for every dictionary (union search); a missing
                    // or unknown id is still an error.
                    let target = req.get("dict").and_then(|v| v.as_i64());
                    let dict = target
                        .and_then(|v| usize::try_from(v).ok())
                        .and_then(|v| state2.dicts.get(v))
                        .cloned();
                    let method = method.to_string();
                    // Same reason as the HTTP handlers: a method may build the
                    // key index, so it runs on the blocking pool instead of
                    // stalling this worker.
                    let dispatch = {
                        let state3 = state2.clone();
                        async move {
                            match (target, dict) {
                                (Some(-1), _) => web::block(move || {
                                    rpc_union(&state3, &method, &params)
                                })
                                .await
                                .unwrap_or_else(|e| Err(e.to_string())),
                                (_, Some(dict)) => web::block(move || {
                                    rpc_dispatch(&state3, &dict, &method, &params)
                                })
                                .await
                                .unwrap_or_else(|e| Err(e.to_string())),
                                _ => Err("unknown dictionary".to_string()),
                            }
                        }
                    };
                    let reply = match dispatch.await {
                        Ok(result) => json!({"id": id, "result": result, "error": null}),
                        Err(e) => json!({"id": id, "result": null, "error": e}),
                    };
                    if session.clone().text(reply.to_string()).await.is_err() {
                        break;
                    }
                }
            }
        }
        let _ = stop_tx.send(());
    });
    Ok(response)
}

/// Browsers send an Origin header; accept only the page served by this same
/// host (requests without Origin, e.g. test clients, are allowed).
fn origin_allowed(req: &HttpRequest) -> bool {
    let Some(origin) = req
        .headers()
        .get(actix_web::http::header::ORIGIN)
        .and_then(|v| v.to_str().ok())
    else {
        return true;
    };
    let host = req
        .headers()
        .get(actix_web::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let authority = origin
        .split("://")
        .nth(1)
        .unwrap_or("")
        .split('/')
        .next()
        .unwrap_or("");
    !host.is_empty() && authority.eq_ignore_ascii_case(host)
}

/// One WebSocket method: the name the client sends and the handler that answers
/// it. Each handler owns a single concern, so changing paging cannot reach into
/// entry rendering or the event broadcasts.
type RpcHandler = fn(&AppState, &Dict, &Value) -> Result<Value, String>;

const RPC_METHODS: [(&str, RpcHandler); 7] = [
    ("suggest_words", rpc_suggest_words),
    ("count_words", rpc_count_words),
    ("load_text", rpc_load_text),
    ("random", rpc_random),
    ("initials", rpc_initials),
    ("jump", rpc_jump),
    ("redirect", rpc_redirect),
];

/// Route a request to its handler; an unknown name is an error reply, not a
/// panic or a silent no-op.
fn rpc_dispatch(
    state: &AppState,
    dict: &Dict,
    method: &str,
    params: &Value,
) -> Result<Value, String> {
    match RPC_METHODS.iter().find(|(name, _)| *name == method) {
        Some((_, handler)) => handler(state, dict, params),
        None => Err("unknown method".to_string()),
    }
}

fn param_str(params: &Value, at: usize) -> &str {
    params.get(at).and_then(|p| p.as_str()).unwrap_or("")
}

fn param_usize(params: &Value, at: usize, default: usize) -> usize {
    params
        .get(at)
        .and_then(|p| p.as_u64())
        .map(|n| n as usize)
        .unwrap_or(default)
}

fn param_bool(params: &Value, at: usize) -> bool {
    params.get(at).and_then(|p| p.as_bool()).unwrap_or(false)
}

fn rpc_suggest_words(_: &AppState, dict: &Dict, params: &Value) -> Result<Value, String> {
    let q = param_str(params, 0);
    let offset = param_usize(params, 1, 0);
    let desc = param_bool(params, 2);
    let regex = param_bool(params, 3);
    let (hits, has_more) = dict.mdx.suggest_page(q, offset, PAGE_SIZE, desc, regex)?;
    let items: Vec<[Value; 2]> = hits.into_iter().map(|(w, k)| [json!(w), json!(k)]).collect();
    Ok(json!({"items": items, "has_more": has_more}))
}

/// Total hits for the status bar. A separate method keeps paging O(page) while
/// the count is the one full-index scan the search UI needs.
fn rpc_count_words(_: &AppState, dict: &Dict, params: &Value) -> Result<Value, String> {
    let q = param_str(params, 0);
    let regex = param_bool(params, 1);
    Ok(json!({"hits": dict.mdx.count_matches(q, regex)?}))
}

/// Union search: one query against every loaded dictionary. Only lookups make
/// sense without a dictionary, so the other methods keep requiring one.
fn rpc_union(state: &AppState, method: &str, params: &Value) -> Result<Value, String> {
    match method {
        "suggest_words" => rpc_suggest_union(state, params),
        "count_words" => rpc_count_union(state, params),
        _ => Err("union mode only serves suggest_words and count_words".to_string()),
    }
}

fn rpc_suggest_union(state: &AppState, params: &Value) -> Result<Value, String> {
    // An empty query is the browse case: each dictionary's first page, merged.
    // Taking one page per dictionary keeps this a PAGE_SIZE x dicts sort, not a
    // merge of every headword.
    let q = param_str(params, 0).trim();
    let desc = param_bool(params, 2);
    let regex = param_bool(params, 3);
    let mut items = Vec::new();
    let mut failed = Vec::new();
    for dict in &state.dicts {
        // One unreadable dictionary (an unsupported compression, a damaged
        // block) must not take the whole union down; it is reported instead.
        match dict.mdx.suggest_page(q, 0, PAGE_SIZE, desc, regex) {
            Ok((hits, _)) => {
                for (word, k) in hits {
                    items.push((word, k, dict.id));
                }
            }
            Err(_) => failed.push(dict.name.clone()),
        }
    }
    Ok(json!({"items": union_items(items), "has_more": false, "failed": failed}))
}

/// Union hit total: sum over dictionaries. A dictionary that fails to build
/// its index is skipped here, matching `suggest_words` skipping it in the list.
fn rpc_count_union(state: &AppState, params: &Value) -> Result<Value, String> {
    let q = param_str(params, 0);
    let regex = param_bool(params, 1);
    let mut hits = 0usize;
    for dict in &state.dicts {
        if let Ok(n) = dict.mdx.count_matches(q, regex) {
            hits += n;
        }
    }
    Ok(json!({"hits": hits}))
}

/// Merge per-dictionary hits into one alphabetized list. Each item carries its
/// dictionary id so the client can open it without leaving union mode.
fn union_items(mut items: Vec<(String, u32, usize)>) -> Vec<[Value; 3]> {
    items.sort_by(|a, b| a.0.cmp(&b.0).then(a.2.cmp(&b.2)).then(a.1.cmp(&b.1)));
    items
        .into_iter()
        .map(|(word, k, dict)| [json!(word), json!(k), json!(dict)])
        .collect()
}

fn rpc_load_text(_: &AppState, dict: &Dict, params: &Value) -> Result<Value, String> {
    let k = param_usize(params, 0, 0) as u32;
    Ok(json!(dict.mdx.text(k)?.unwrap_or_default()))
}

fn rpc_random(_: &AppState, dict: &Dict, params: &Value) -> Result<Value, String> {
    let _ = params;
    let index = dict.mdx.index()?;
    let i = rand_index(index.words.len());
    Ok(json!({"word": index.words[i], "k_id": (i + 1) as u32}))
}

fn rpc_initials(_: &AppState, dict: &Dict, params: &Value) -> Result<Value, String> {
    let count = param_usize(params, 0, 64);
    Ok(json!(dict.mdx.anchors(count)?))
}

fn rpc_jump(_: &AppState, dict: &Dict, params: &Value) -> Result<Value, String> {
    let at = param_usize(params, 0, 0);
    let desc = param_bool(params, 1);
    let n = dict.mdx.index()?.words.len();
    let at = at.min(n.saturating_sub(1));
    let offset = if desc {
        n.saturating_sub(1).saturating_sub(at)
    } else {
        at
    };
    Ok(json!({"offset": offset}))
}

/// Broadcast the picked entry to every attached client of this dictionary.
fn rpc_redirect(state: &AppState, dict: &Dict, params: &Value) -> Result<Value, String> {
    let k = params.get(0).cloned().unwrap_or(Value::Null);
    let _ = state.tx.send(
        json!({"event": "redirect", "dict": dict.id, "params": [k]}).to_string(),
    );
    Ok(Value::Null)
}

fn help() -> ! {
    println!(
        "prev — single-file MDict (.mdx) viewer\n\
         \n\
         usage: prev <path>... [-g GROUP]... [--ai-config FILE] [--port N] [--base PATH]\n\
         \x20      prev rev <path>... (--gloss TERMS | --describe TEXT) [-n N] [--json]\n\
         \n\
         \x20 <path>            .mdx file, or a directory searched for *.mdx\n\
         \x20 -g, --group NAME   add the paths listed in NAME.txt\n\
         \x20 --ai-config FILE   read PREV_AI_* from an env-style file\n\
         \x20 --port N          listen port on 127.0.0.1 (default 3030)\n\
         \x20 --base PATH       public mount prefix (default /mdx-preview)\n\
         \x20 -h, --help        show this help\n\
         \x20 -V, --version     print the version\n\
         \n\
         rev finds headwords from meaning instead of spelling. Each --gloss is one\n\
         concept whose comma-separated terms are alternatives; concepts are ANDed.\n\
         \x20 --gloss A,B       one concept, e.g. --gloss 穷,困 --gloss 迟钝\n\
         \x20 --describe TEXT   plan the terms from a sentence (provider, else local)\n\
         \x20 --head WORD       a word the user named; ranks headwords repeating it\n\
         \x20 -n N              print N hits (default 5)\n\
         \x20 --json            machine-readable plan, answer, and hits\n\
         \n\
         groups: NAME.txt under $PREVIEW_GROUP_DIR, else %APPDATA%\\prev\\groups\n\
         (POSIX: $XDG_CONFIG_HOME/prev/groups); one path per line, # comments,\n\
         relative paths resolve against the group file. -g repeats.\n\
         env: PREVIEW_BASE is the default when --base is absent; PREV_AI_CONFIG\n\
         names a default AI config file; real PREV_AI_* variables override it"
    );
    std::process::exit(0);
}

fn version() -> ! {
    println!("prev {} (built {})", env!("CARGO_PKG_VERSION"), env!("PREV_BUILD_TIME"));
    std::process::exit(0);
}

fn usage() -> ! {
    eprintln!("prev: invalid arguments; try --help");
    std::process::exit(2);
}

/// Comma-separated alternatives: `--gloss 穷,困,贫`. Both comma forms are
/// accepted, and blanks are dropped so a trailing comma cannot add an
/// alternative that never matches anything.
fn terms(raw: &str) -> Vec<String> {
    raw.split([',', '，'])
        .map(str::trim)
        .filter(|term| !term.is_empty())
        .map(str::to_string)
        .collect()
}

/// `prev rev`: print the ranked answer and exit. The plan and the ranking are
/// the only inputs, so the same command always shows the same answer.
fn run_reverse(
    dicts: &[Arc<Dict>],
    plan: reverse::Plan,
    origin: Option<&str>,
    limit: usize,
    as_json: bool,
) {
    let started = std::time::Instant::now();
    let answer = reverse::search(dicts, &plan, limit);
    if as_json {
        let items: Vec<Value> = answer
            .hits
            .iter()
            .map(|hit| {
                let matched: Vec<&str> = hit
                    .matched
                    .iter()
                    .map(String::as_str)
                    .filter(|term| !term.is_empty())
                    .collect();
                json!({
                    "dict": hit.dict,
                    "dict_name": dicts[hit.dict].name,
                    "k_id": hit.k_id,
                    "word": hit.word,
                    "matched": matched,
                    "groups": hit.matched.iter().filter(|term| !term.is_empty()).count(),
                    "snippet": hit.snippet(),
                })
            })
            .collect();
        println!(
            "{}",
            json!({
                "plan": origin,
                "groups": plan.groups.len(),
                "complete": answer.complete,
                "indexed": answer.indexed,
                "verified": answer.verified,
                "ms": started.elapsed().as_millis(),
                "items": items,
            })
        );
        return;
    }
    if let Some(origin) = origin {
        println!("prev: plan {origin}");
    }
    if !answer.indexed {
        println!("prev: a dictionary has no gloss index and was skipped");
    }
    if answer.hits.is_empty() {
        println!("prev: no entry matched all {} groups", plan.groups.len());
        return;
    }
    println!(
        "prev: {} hit(s) after reading {} bodies, {} groups, {} ms{}",
        answer.hits.len(),
        answer.verified,
        plan.groups.len(),
        started.elapsed().as_millis(),
        if answer.complete { "" } else { ", partial" }
    );
    for (i, hit) in answer.hits.iter().enumerate() {
        println!("{}. {}  [{}]", i + 1, hit.word, dicts[hit.dict].name);
        let matched: Vec<&str> = hit
            .matched
            .iter()
            .map(String::as_str)
            .filter(|term| !term.is_empty())
            .collect();
        println!(
            "   match: {} of {}",
            if matched.is_empty() { "-".to_string() } else { matched.join(" / ") },
            plan.groups.len()
        );
        println!("   {}", hit.snippet());
    }
}

/// Directory searched by `-g NAME`; `--group ./file.txt` bypasses it.
fn group_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("PREVIEW_GROUP_DIR") {
        return PathBuf::from(dir);
    }
    if let Some(appdata) = std::env::var_os("APPDATA") {
        return PathBuf::from(appdata).join("prev").join("groups");
    }
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config")
        });
    base.join("prev").join("groups")
}

/// One group: either an existing file, or `NAME.txt` under `group_dir()`.
fn load_group(spec: &str) -> Result<Vec<String>, String> {
    let direct = PathBuf::from(spec);
    let file = if direct.is_file() {
        direct
    } else {
        let dir = group_dir();
        let named = dir.join(format!("{spec}.txt"));
        if !named.is_file() {
            return Err(missing_group(spec, &dir));
        }
        named
    };
    let text = fs::read_to_string(&file).map_err(|e| format!("{}: {e}", file.display()))?;
    let base = file.parent().unwrap_or_else(|| Path::new("."));
    Ok(parse_group(&text, base))
}

/// One path per line, `#` starts a comment, blanks are skipped, and a relative
/// path is resolved against the group file so a group can sit next to its
/// dictionaries.
fn parse_group(text: &str, base: &Path) -> Vec<String> {
    text.lines()
        .map(|line| line.split('#').next().unwrap_or("").trim())
        .filter(|line| !line.is_empty())
        .map(|line| {
            let path = PathBuf::from(line);
            if path.is_absolute() {
                line.to_string()
            } else {
                base.join(path).to_string_lossy().into_owned()
            }
        })
        .collect()
}

fn missing_group(spec: &str, dir: &Path) -> String {
    let mut names: Vec<String> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("txt") {
                path.file_stem().map(|s| s.to_string_lossy().into_owned())
            } else {
                None
            }
        })
        .collect();
    names.sort();
    if names.is_empty() {
        format!("unknown group {spec:?}: no group files in {}", dir.display())
    } else {
        format!("unknown group {spec:?}: available: {}", names.join(", "))
    }
}

fn is_mdx(path: &Path) -> bool {
    path.extension()
        .map(|e| e.eq_ignore_ascii_case("mdx"))
        .unwrap_or(false)
}

fn walk_dir(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    children.sort();
    for child in children {
        let Ok(meta) = fs::symlink_metadata(&child) else {
            continue;
        };
        // Symlinked directories can loop; direct symlinked files still work.
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            walk_dir(&child, out);
        } else if is_mdx(&child) {
            out.push(child);
        }
    }
}

/// Expand files and directories into one deterministic, deduplicated list.
fn discover(inputs: &[String]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for raw in inputs {
        let path = PathBuf::from(raw);
        if !path.exists() {
            eprintln!("prev: no such file or directory: {raw}");
            std::process::exit(1);
        }
        if path.is_dir() {
            walk_dir(&path, &mut out);
        } else if is_mdx(&path) {
            out.push(path);
        } else {
            eprintln!("prev: not an .mdx file: {raw}");
            std::process::exit(1);
        }
    }
    out.sort();
    let mut seen = HashSet::new();
    out.retain(|p| seen.insert(fs::canonicalize(p).unwrap_or_else(|_| p.clone())));
    out
}

/// Watch each dictionary directory (recursively, so nested `css/` and `js/`
/// overrides reload too) and fan a reload event out to every client viewing
/// that dictionary.
fn spawn_watcher(dirs: Vec<(PathBuf, Vec<usize>)>, tx: broadcast::Sender<String>) {
    std::thread::spawn(move || {
        use notify::{RecursiveMode, Watcher};
        let (raw_tx, raw_rx) = std::sync::mpsc::channel();
        let mut watcher = match notify::recommended_watcher(move |res| {
            let _ = raw_tx.send(res);
        }) {
            Ok(w) => w,
            Err(e) => {
                eprintln!("prev: file watch disabled: {e}");
                return;
            }
        };
        let mut seen = HashSet::new();
        for (dir, _) in &dirs {
            if seen.insert(dir.clone()) {
                if let Err(e) = watcher.watch(dir, RecursiveMode::Recursive) {
                    eprintln!("prev: cannot watch {}: {e}", dir.display());
                }
            }
        }
        for res in raw_rx {
            let Ok(event) = res else {
                continue;
            };
            let edited = event.paths.iter().any(|p| is_hot_reloadable(p));
            if !edited {
                continue;
            }
            for (dir, ids) in &dirs {
                if event.paths.iter().any(|p| p.starts_with(dir)) {
                    for id in ids {
                        let _ = tx.send(json!({"event": "reload", "dict": id}).to_string());
                    }
                }
            }
        }
    });
}

/// Explicit PREV_AI_CONFIG wins, then ./prev.env, then the per-user config
/// directory used by dictionary groups.
fn default_ai_config() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("PREV_AI_CONFIG") {
        return Some(PathBuf::from(path));
    }
    let local = PathBuf::from("prev.env");
    if local.is_file() {
        return Some(local);
    }
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
            std::env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".config"))
        });
    let path = base.join("prev").join("ai.env");
    path.is_file().then_some(path)
}

#[actix_web::main]
async fn main() -> std::io::Result<()> {
    let mut inputs: Vec<String> = Vec::new();
    let mut groups: Vec<String> = Vec::new();
    let mut port: u16 = 3030;
    let mut base = std::env::var("PREVIEW_BASE").unwrap_or_else(|_| "/mdx-preview".into());
    let mut ai_config_path: Option<PathBuf> = None;
    let mut args = std::env::args().skip(1).peekable();
    // `prev rev` answers a meaning query and exits. It is the only mode that
    // sets the plan, so a server started by mistake cannot run one.
    let reverse = args.peek().map(String::as_str) == Some("rev");
    if reverse {
        args.next();
    }
    let mut gloss_groups: Vec<Vec<String>> = Vec::new();
    let mut head_terms: Vec<String> = Vec::new();
    let mut describe: Option<String> = None;
    let mut rev_limit: usize = 5;
    let mut rev_json = false;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--port" | "-p" if !reverse => {
                port = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or_else(|| usage())
            }
            "--base" | "-b" => base = args.next().unwrap_or_else(|| usage()),
            "--group" | "-g" => groups.push(args.next().unwrap_or_else(|| usage())),
            "--ai-config" => {
                ai_config_path = Some(PathBuf::from(args.next().unwrap_or_else(|| usage())))
            }
            "--help" | "-h" => help(),
            "--version" | "-V" => version(),
            "--gloss" | "--head" | "--describe" | "-n" | "--json" if !reverse => usage(),
            "--gloss" => gloss_groups.push(
                args.next()
                    .map(|raw| terms(&raw))
                    .unwrap_or_default(),
            ),
            "--head" => head_terms.push(args.next().unwrap_or_else(|| usage())),
            "--describe" => describe = Some(args.next().unwrap_or_else(|| usage())),
            "-n" => {
                rev_limit = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .filter(|n: &usize| *n > 0)
                    .unwrap_or_else(|| usage())
            }
            "--json" => rev_json = true,
            _ => inputs.push(a),
        }
    }
    if reverse && describe.is_some() && !gloss_groups.iter().all(Vec::is_empty) {
        eprintln!("prev: --describe and --gloss are two ways to give a plan; pick one");
        std::process::exit(2);
    }
    if reverse && describe.is_none() && gloss_groups.iter().all(Vec::is_empty) {
        eprintln!("prev: rev needs --gloss TERMS or --describe TEXT");
        std::process::exit(2);
    }
    for spec in &groups {
        match load_group(spec) {
            Ok(paths) => inputs.extend(paths),
            Err(e) => {
                eprintln!("prev: {e}");
                std::process::exit(2);
            }
        }
    }
    if inputs.is_empty() {
        usage();
    }
    let base = normalize_base(&base);
    let files = discover(&inputs);
    if files.is_empty() {
        eprintln!("prev: no .mdx files found");
        std::process::exit(1);
    }

    let mut dicts: Vec<Arc<Dict>> = Vec::new();
    for path in files {
        match open(&path) {
            Ok(mdx) => {
                let id = dicts.len();
                dicts.push(Arc::new(Dict::new(id, path, mdx)));
            }
            Err(e) => eprintln!("prev: skipping {}: {e}", path.display()),
        }
    }
    if dicts.is_empty() {
        eprintln!("prev: no readable dictionaries");
        std::process::exit(1);
    }
    if dicts.iter().all(|d| d.mdx.count() == 0) {
        eprintln!("prev: no entries in {}", inputs.join(", "));
        std::process::exit(1);
    }
    let _ = BASE.set(base.clone());

    let total: usize = dicts.iter().map(|d| d.mdx.count()).sum();
    if dicts.len() == 1 {
        println!(
            "prev: {} headwords from {}",
            dicts[0].mdx.count(),
            dicts[0].path.display()
        );
    } else {
        println!("prev: {} dictionaries, {total} entries", dicts.len());
    }

    let ai_path = ai_config_path.or_else(default_ai_config);
    let ai_config = match AiConfig::load(ai_path.as_deref()) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("prev: {error}");
            std::process::exit(2);
        }
    };
    if let Some(path) = ai_path.as_deref() {
        if ai_config.is_some() {
            println!("prev: AI config {}", path.display());
        }
    }
    if let Some(path) = log::path_display() {
        println!("prev: log {path}");
    }
    log::event("startup", json!({
        "version": env!("CARGO_PKG_VERSION"),
        "build": env!("PREV_BUILD_TIME"),
        "ai": ai_config.is_some(),
        "dicts": dicts
            .iter()
            .map(|dict| json!({
                "id": dict.id,
                "name": dict.name,
                "entries": dict.mdx.count(),
                "path": dict.path.display().to_string(),
            }))
            .collect::<Vec<_>>(),
    }));

    if reverse {
        // Local plans need the postings for their frequencies; a search needs
        // the index anyway. Building it here keeps the reported search time
        // free of the build.
        for dict in &dicts {
            let _ = dict.gloss();
        }
        let planned = describe
            .as_deref()
            .map(|text| plan::build(&dicts, ai_config.as_ref(), text));
        let (plan, origin) = match planned {
            Some(planned) => {
                let label = planned.label();
                (planned.plan, Some(label))
            }
            None => (
                reverse::Plan {
                    groups: gloss_groups,
                    head: head_terms,
                },
                None,
            ),
        };
        if plan.groups.is_empty() {
            eprintln!("prev: no usable search terms in that description");
            std::process::exit(1);
        }
        run_reverse(&dicts, plan, origin.as_deref(), rev_limit, rev_json);
        std::process::exit(0);
    }

    let (tx, _rx) = broadcast::channel(32);
    let mut watch: Vec<(PathBuf, Vec<usize>)> = Vec::new();
    for dict in &dicts {
        let dir = dict
            .path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        // Event paths arrive absolute (and canonicalized on Windows), so watch
        // and compare the canonical directory.
        let dir = fs::canonicalize(&dir).unwrap_or(dir);
        match watch.iter_mut().find(|(p, _)| *p == dir) {
            Some((_, ids)) => ids.push(dict.id),
            None => watch.push((dir, vec![dict.id])),
        }
    }
    spawn_watcher(watch, tx.clone());
    let state = web::Data::new(AppState {
        dicts,
        tx,
        ai_slots: Arc::new(Semaphore::new(AI_SLOTS)),
        ai_config,
    });
    let listening = format!("listening on http://127.0.0.1:{port}{base}/");
    let server = HttpServer::new(move || {
        App::new()
            .app_data(state.clone())
            .configure(root)
            .service(web::scope(base.as_str()).configure(routes))
            .default_service(web::to(fallback))
    })
    .bind(("127.0.0.1", port));
    let server = match server {
        Ok(server) => server,
        Err(e) => {
            eprintln!("prev: cannot listen on 127.0.0.1:{port}: {e}");
            eprintln!("prev: another instance is probably using that port; try --port N");
            std::process::exit(1);
        }
    };
    println!("{listening}");
    server.run().await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 14-entry fixture under tests/fixtures: definitions with 解释 labels,
    /// two concept dictionaries (【…】 and [ … ]), one entry without labels.
    fn tiny() -> Vec<Arc<Dict>> {
        let path = PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/tiny.mdx"
        ));
        let mdx = open(&path).expect("tiny fixture opens");
        vec![Arc::new(Dict::new(0, path, mdx))]
    }

    fn tool(name: &str, args: Value) -> crate::ai::ToolCall {
        crate::ai::ToolCall {
            id: "call_test".to_string(),
            name: name.to_string(),
            args,
        }
    }

    fn words(outcome: &aitools::Outcome) -> Vec<String> {
        outcome.result["data"]["items"]
            .as_array()
            .map(|rows| {
                rows.iter()
                    .filter_map(|row| row["word"].as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn fixture_gloss_search_hits_the_definition() {
        let out = aitools::execute(&tiny(), &tool("search_glosses", json!({"text": "穷苦"})));
        assert!(out.ok, "{}", out.result);
        assert_eq!(out.result["data"]["total"], 1);
        assert_eq!(words(&out), vec!["人穷嘴碎"]);
    }

    #[test]
    fn fixture_conjunction_requires_both_terms() {
        let out = aitools::execute(
            &tiny(),
            &tool("search_glosses", json!({"text": "穷", "also": ["说话"]})),
        );
        assert_eq!(out.result["data"]["total"], 1, "{}", out.result);
        assert_eq!(words(&out), vec!["人穷嘴碎"]);
    }

    #[test]
    fn fixture_gloss_scope_skips_examples() {
        // "少说几句" lives only in 人穷嘴碎's 示例 block.
        let out = aitools::execute(
            &tiny(),
            &tool("search_glosses", json!({"text": "少说几句"})),
        );
        assert_eq!(out.result["data"]["total"], 0, "{}", out.result);
    }

    #[test]
    fn fixture_ranking_puts_headword_matches_first() {
        let out = aitools::execute(
            &tiny(),
            &tool("search_glosses", json!({"text": "穷", "also": ["文"]})),
        );
        assert_eq!(words(&out).first().map(String::as_str), Some("穷而后工"), "{:?}", words(&out));
    }

    #[test]
    fn fixture_concept_intersection_returns_the_bridge() {
        let out = aitools::execute(
            &tiny(),
            &tool("lookup_concept", json!({"concept": "穷困", "also": "诗文", "dict": 0})),
        );
        assert!(out.ok, "{}", out.result);
        assert_eq!(words(&out), vec!["穷而后工"]);
        assert_eq!(out.result["data"]["expanded"], false);
    }

    #[test]
    fn fixture_concept_expands_by_shared_character() {
        let out = aitools::execute(
            &tiny(),
            &tool("lookup_concept", json!({"concept": "贫穷", "also": "文学", "dict": 0})),
        );
        assert_eq!(out.result["data"]["expanded"], true, "{}", out.result);
        assert!(words(&out).contains(&"穷而后工".to_string()), "{:?}", words(&out));
    }

    #[test]
    fn fixture_concept_reads_square_brackets() {
        let out = aitools::execute(
            &tiny(),
            &tool("lookup_concept", json!({"concept": "四字页", "dict": 0})),
        );
        assert_eq!(words(&out), vec!["一座皆惊", "一坐一起"]);
    }

    fn plan_of(groups: &[&[&str]]) -> reverse::Plan {
        reverse::Plan {
            groups: groups
                .iter()
                .map(|group| group.iter().map(|term| term.to_string()).collect())
                .collect(),
            head: Vec::new(),
        }
    }

    #[test]
    fn fixture_reverse_ands_the_groups() {
        let answer = reverse::search(&tiny(), &plan_of(&[&["穷"], &["说话"]]), 5);
        assert!(answer.complete, "{:?}", answer.hits.len());
        assert_eq!(
            answer.hits.first().map(|hit| hit.word.as_str()),
            Some("人穷嘴碎")
        );
    }

    #[test]
    fn fixture_reverse_downgrades_to_partial() {
        // "zzz" has no posting at all, so the second group cannot be met.
        let answer = reverse::search(&tiny(), &plan_of(&[&["穷"], &["zzz"]]), 5);
        assert!(!answer.complete);
        assert!(!answer.hits.is_empty());
        assert!(answer.hits.iter().all(|hit| hit.matched[1].is_empty()));
    }

    #[test]
    fn fixture_reverse_repeats_itself() {
        let plan = plan_of(&[&["穷"], &["文"]]);
        let ids = |plan: &reverse::Plan| -> Vec<u32> {
            reverse::search(&tiny(), plan, 5)
                .hits
                .iter()
                .map(|hit| hit.k_id)
                .collect()
        };
        assert_eq!(ids(&plan), ids(&plan));
    }

    fn rw(body: &str) -> String {
        rewrite_links_with("/i/", "/r/", body, |word| {
            if word == "foo" {
                Some(7)
            } else {
                None
            }
        })
    }

    #[test]
    fn rewrites_entry_links() {
        assert_eq!(
            rw(r#"<a href="entry://foo">x</a>"#),
            r#"<a href="/i/7">x</a>"#
        );
        assert_eq!(
            rw("<a href='entry://foo#part'>x</a>"),
            "<a href='/i/7'>x</a>"
        );
    }

    #[test]
    fn rewrites_sound_links() {
        assert_eq!(
            rw(r#"<audio src="sound://a b.mp3"></audio>"#),
            r#"<audio src="/r/a%20b.mp3"></audio>"#
        );
    }

    #[test]
    fn leaves_unknown_and_non_links_alone() {
        let body = r#"<a href="entry://missing">m</a><span data-x="entry://foo">d</span><p>entry://foo</p>"#;
        assert_eq!(rw(body), body);
    }

    #[test]
    fn leaves_prefixed_values_alone() {
        let body = r#"<a href="?u=entry://foo">x</a>"#;
        assert_eq!(rw(body), body);
    }

    /// `dict_base` writes the route and `dict_from_referer` reads it back; a
    /// change to one without the other would silently break root-absolute
    /// resources, so the pair is pinned together.
    #[test]
    fn dict_route_round_trips() {
        for base in ["", "/mdx-preview", "/deep/nested"] {
            let built = dict_base(base, 3, "res");
            assert_eq!(built, format!("{base}/api/d/3/res/"));
            let referer = format!("{base}/api/d/3/item/17");
            assert_eq!(dict_from_referer(&referer), Some(3));
        }
        assert_eq!(dict_from_referer("https://example.com/other/1"), None);
    }

    #[test]
    fn group_files_are_lines_with_comments() {
        let base = std::env::temp_dir();
        let absolute = base.join("a.mdx");
        let text = format!("# 注释\n\n{}\nb.mdx  # 行尾注释\n  sub/c.mdx  \n", absolute.display());
        let got = parse_group(&text, &base);
        assert_eq!(got.len(), 3);
        assert_eq!(got[0], absolute.to_string_lossy());
        assert_eq!(got[1], base.join("b.mdx").to_string_lossy());
        assert_eq!(got[2], base.join("sub/c.mdx").to_string_lossy());
    }

    #[test]
    fn union_merges_by_headword_then_dictionary() {
        let items = vec![
            ("beta".to_string(), 2, 1),
            ("alpha".to_string(), 1, 0),
            ("beta".to_string(), 3, 0),
        ];
        let got = union_items(items);
        assert_eq!(got.len(), 3);
        let shape: Vec<(String, u64, u64)> = got
            .iter()
            .map(|row| {
                (
                    row[0].as_str().unwrap_or("").to_string(),
                    row[1].as_u64().unwrap_or(0),
                    row[2].as_u64().unwrap_or(0),
                )
            })
            .collect();
        assert_eq!(
            shape,
            vec![
                ("alpha".to_string(), 1, 0),
                ("beta".to_string(), 3, 0),
                ("beta".to_string(), 2, 1),
            ]
        );
    }

    #[test]
    fn if_none_match_is_weak_and_list_aware() {
        let tag = "W/\"abc-1\"";
        assert!(etag_list_matches(tag, tag));
        assert!(etag_list_matches("\"abc-1\"", tag), "weak/strong compare equal");
        assert!(etag_list_matches("W/\"x\", W/\"abc-1\"", tag));
        assert!(etag_list_matches("*", tag));
        assert!(!etag_list_matches("W/\"abc-2\"", tag));
        assert!(!etag_list_matches("", tag));
    }

    /// A dictionary is identified by its files, not by the index the URL
    /// carries: replacing the .mdx/.mdd behind `d/0` must change the tag.
    #[test]
    fn fingerprint_tracks_the_files() {
        let dir = std::env::temp_dir().join(format!("prev-fingerprint-{}", std::process::id()));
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

    #[test]
    fn export_filename_keeps_it_a_single_name() {
        assert_eq!(export_filename("成语词典", "a/b:c", 3), "成语词典-a_b_c-3.html");
        assert_eq!(export_filename("d", "", 1), "d-全部词条-1.html");
        let long = "长".repeat(60);
        let name = export_filename("d", &long, 2);
        assert!(name.chars().count() <= 2 + 40 + 40 + 5);
    }

    #[test]
    fn export_escapes_entry_titles_but_not_bodies() {
        assert_eq!(escape_html("a<b>&\"c\""), "a&lt;b&gt;&amp;&quot;c&quot;");
    }
}

#[cfg(test)]
mod chat_tests {
    use super::*;
    use serde_json::json;

    /// Raw HTTP stub: one connection per reply, request body recorded. Each
    /// reply is a `(content-type, body)` pair served in order.
    fn stub(
        replies: Vec<(&'static str, Vec<u8>)>,
    ) -> (String, Arc<std::sync::Mutex<Vec<String>>>, std::thread::JoinHandle<()>) {
        use std::io::Write;
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        let handle = std::thread::spawn(move || {
            for (mime, body) in replies {
                let (mut sock, _) = listener.accept().unwrap();
                let request = read_request(&mut sock);
                log.lock().unwrap().push(request);
                write!(
                    sock,
                    "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nConnection: close\r\n\r\n"
                )
                .unwrap();
                let _ = sock.write_all(&body);
                let _ = sock.flush();
            }
        });
        (format!("http://{addr}/v1/chat/completions"), seen, handle)
    }

    fn read_request(sock: &mut std::net::TcpStream) -> String {
        use std::io::Read;
        let mut seen = Vec::new();
        let mut byte = [0u8; 1];
        while let Ok(1) = sock.read(&mut byte) {
            seen.push(byte[0]);
            if seen.ends_with(b"\r\n\r\n") {
                break;
            }
        }
        let head = String::from_utf8_lossy(&seen).to_ascii_lowercase();
        let length = head
            .lines()
            .find_map(|line| line.strip_prefix("content-length:"))
            .and_then(|value| value.trim().parse::<usize>().ok())
            .unwrap_or(0);
        let mut body = vec![0u8; length];
        let _ = sock.read_exact(&mut body);
        String::from_utf8_lossy(&body).into_owned()
    }

    fn config(url: String) -> AiConfig {
        AiConfig {
            url,
            model: "stub".to_string(),
            key: None,
            reasoning: None,
        }
    }

    fn input(text: &str) -> ChatInput {
        ChatInput {
            turns: vec![Turn {
                role: "user",
                content: text.to_string(),
            }],
            active: None,
        }
    }

    fn drain(rx: &mut mpsc::UnboundedReceiver<ChatMsg>) -> (Vec<&'static str>, Vec<String>, Value) {
        let mut kinds = Vec::new();
        let mut deltas = Vec::new();
        let mut done = Value::Null;
        while let Ok(msg) = rx.try_recv() {
            match msg {
                ChatMsg::Ready => kinds.push("status"),
                ChatMsg::Tool(payload) => {
                    assert_eq!(payload["status"], "ok");
                    kinds.push("tool");
                }
                ChatMsg::Delta(text) => {
                    kinds.push("delta");
                    deltas.push(text);
                }
                ChatMsg::Citation(_) => kinds.push("citation"),
                ChatMsg::Done(payload) => {
                    kinds.push("done");
                    done = payload;
                }
                ChatMsg::Fail { .. } => kinds.push("error"),
            }
        }
        (kinds, deltas, done)
    }

    /// A provider that ignores tool_choice and serializes the call as DSML text
    /// must fail the turn, not render markup as an answer.
    #[test]
    fn tool_markup_in_content_fails_the_turn() {
        let reply = json!({"choices": [{"message": {
            "content": "<｜DSML｜tool_calls><｜DSML｜invoke name=\"search_words\">"
        }}]});
        let (url, _seen, server) = stub(vec![("application/json", reply.to_string().into_bytes())]);
        let (tx, mut rx) = mpsc::unbounded_channel();
        run_chat(config(url), &[], input("穷"), tx);
        server.join().unwrap();
        let (kinds, deltas, _done) = drain(&mut rx);
        assert_eq!(kinds, vec!["error"]);
        assert!(deltas.is_empty(), "{deltas:?}");
    }

    #[test]
    fn valid_history_is_accepted() {
        let body = json!({"messages": [
            {"role": "user", "content": "Dutch oven 是什么"},
            {"role": "assistant", "content": "在被窝里放屁后把被子捂紧。"},
            {"role": "user", "content": "还有别的说法吗"},
        ]});
        let input = parse_chat(&body).unwrap();
        assert_eq!(input.turns.len(), 3);
        assert_eq!(input.turns[2].role, "user");
        assert!(input.active.is_none());
    }

    #[test]
    fn active_is_an_id_pair_only() {
        let body = json!({"messages": [{"role": "user", "content": "x"}],
            "active": {"dict": 0, "k_id": 42, "text": "client supplied"}});
        let active = parse_chat(&body).unwrap().active.unwrap();
        assert_eq!(active.dict, 0);
        assert_eq!(active.k_id, 42);
    }

    #[test]
    fn invalid_history_is_rejected() {
        let too_many: Vec<Value> = (0..9)
            .map(|_| json!({"role": "user", "content": "x"}))
            .collect();
        let cases = vec![
            json!({}),
            json!({"messages": []}),
            json!({"messages": too_many}),
            json!({"messages": [{"role": "tool", "content": "x"}]}),
            json!({"messages": [{"role": "system", "content": "x"}]}),
            json!({"messages": [{"role": "user", "content": "x"}, {"role": "assistant", "content": "y"}]}),
            json!({"messages": [{"role": "user", "content": "   "}]}),
            json!({"messages": [{"role": "user", "content": "a".repeat(MAX_TURN_CHARS + 1)}]}),
            json!({"messages": [{"role": "user", "content": 7}]}),
        ];
        for case in cases {
            assert!(parse_chat(&case).is_err(), "{case}");
        }
    }

    /// No tool calls: the first reply is the whole answer, one provider call.
    /// A search that finds nothing gets one more round with tool_choice auto,
    /// so the model can retry with other words before it has to answer.
    #[test]
    fn empty_search_retries_one_more_round() {
        let miss = json!({"choices": [{"message": {
            "content": "",
            "tool_calls": [{"id": "call_1", "type": "function", "function": {
                "name": "search_words", "arguments": "{\"query\":\"zzz\"}"}}]
        }}]});
        let retry = json!({"choices": [{"message": {
            "content": "",
            "tool_calls": [{"id": "call_2", "type": "function", "function": {
                "name": "search_words", "arguments": "{\"query\":\"qqq\"}"}}]
        }}]});
        let answer = format!(
            "{}",
            json!({"choices": [{"message": {"content": "没找到"}}]})
        )
        .into_bytes();
        let (url, seen, server) = stub(vec![
            ("application/json", miss.to_string().into_bytes()),
            ("application/json", retry.to_string().into_bytes()),
            ("application/json", answer),
            ("text/event-stream", format!("data: {}", json!({"choices": [{"delta": {"content": "没找到"}}]})).into_bytes()),
        ]);
        let (tx, mut rx) = mpsc::unbounded_channel();
        run_chat(config(url), &[], input("查个不存在的词"), tx);
        server.join().unwrap();
        let (kinds, deltas, done) = drain(&mut rx);
        assert_eq!(kinds, vec!["status", "tool", "tool", "delta", "done"]);
        assert_eq!(deltas, vec!["没找到".to_string()]);
        assert_eq!(done["rounds"], 4);
        assert_eq!(done["tool_calls"], 2);

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 4);
        let retry_body: Value = serde_json::from_str(&seen[1]).unwrap();
        assert_eq!(retry_body["tool_choice"], "auto");
        let last = retry_body["messages"].as_array().unwrap().last().unwrap();
        assert!(last["content"].as_str().unwrap().contains("zzz"), "{last}");
        let answer_body: Value = serde_json::from_str(&seen[2]).unwrap();
        assert_eq!(answer_body["tool_choice"], "auto");
        assert_eq!(answer_body["stream"], false);
        let last = answer_body["messages"].as_array().unwrap().last().unwrap();
        assert!(last["content"].as_str().unwrap().contains("qqq"), "{last}");
        let stream_body: Value = serde_json::from_str(&seen[3]).unwrap();
        assert_eq!(stream_body["tool_choice"], "none");
        assert_eq!(stream_body["stream"], true);
    }

    #[test]
    fn no_tool_reply_is_one_delta_and_one_call() {
        let reply = json!({"choices": [{"message": {"content": "词典未收录 petrichor。"}}]});
        let (url, seen, server) = stub(vec![("application/json", reply.to_string().into_bytes())]);
        let (tx, mut rx) = mpsc::unbounded_channel();
        run_chat(config(url), &[], input("petrichor 是什么"), tx);
        server.join().unwrap();
        let (kinds, deltas, done) = drain(&mut rx);
        assert_eq!(kinds, vec!["status", "delta", "done"]);
        assert_eq!(deltas, vec!["词典未收录 petrichor。".to_string()]);
        assert_eq!(done["rounds"], 1);
        assert_eq!(done["tool_calls"], 0);
        assert!(done["total_ms"].as_u64().is_some());

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "fast path must not call the provider twice");
        let body: Value = serde_json::from_str(&seen[0]).unwrap();
        assert_eq!(body["stream"], false);
        assert_eq!(body["tool_choice"], "required");
        assert_eq!(body["messages"][0]["role"], "system");
        assert!(body["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("已加载词典"));
        assert_eq!(body["tools"].as_array().unwrap().len(), 7);
    }

    /// One tool round: status, tool, streamed deltas, done, two calls.
    #[test]
    fn tool_round_streams_the_final_answer() {
        let first = json!({"choices": [{"message": {
            "content": "",
            "tool_calls": [{"id": "call_1", "type": "function", "function": {
                "name": "list_dictionaries", "arguments": "{}"}}]
        }}]});
        let second = format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({"choices": [{"delta": {"content": "你好"}}]})
        )
        .into_bytes();
        let (url, seen, server) = stub(vec![
            ("application/json", first.to_string().into_bytes()),
            ("text/event-stream", second.to_vec()),
        ]);
        let (tx, mut rx) = mpsc::unbounded_channel();
        run_chat(config(url), &[], input("有哪些词典"), tx);
        server.join().unwrap();
        let (kinds, deltas, done) = drain(&mut rx);
        assert_eq!(kinds, vec!["status", "tool", "delta", "done"]);
        assert_eq!(deltas, vec!["你好".to_string()]);
        assert_eq!(done["rounds"], 2);
        assert_eq!(done["tool_calls"], 1);

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        let second: Value = serde_json::from_str(&seen[1]).unwrap();
        assert_eq!(second["stream"], true);
        assert_eq!(second["tool_choice"], "none");
        let messages = second["messages"].as_array().unwrap();
        let tool_message = messages
            .iter()
            .rev()
            .find(|message| message["role"] == "tool")
            .unwrap();
        assert_eq!(tool_message["tool_call_id"], "call_1");
        assert_eq!(messages.last().unwrap()["role"], "user");
        assert!(messages.last().unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("不要再调用工具"));
        let tool_content = tool_message["content"].as_str().unwrap();
        let result: Value = serde_json::from_str(tool_content).unwrap();
        assert_eq!(result["ok"], true);
        assert_eq!(result["data"]["items"], json!([]));
        let assistant = messages
            .iter()
            .find(|message| message["role"] == "assistant")
            .unwrap();
        assert_eq!(assistant["tool_calls"][0]["function"]["name"], "list_dictionaries");
    }

    /// The log's hit list is what an eval reads to locate a target. Ranks carry
    /// the page offset and the list stops at the page the model actually saw.
    #[test]
    fn tool_digest_keeps_rank_and_caps_rows() {
        let rows: Vec<Value> = (1..=25)
            .map(|id| json!({"k_id": id, "word": format!("w{id}"), "dict": 0}))
            .collect();
        let outcome = aitools::Outcome {
            ok: true,
            result: json!({"ok": true, "data": {
                "items": rows,
                "total": 25,
                "offset": 5,
                "has_more": true,
                "indexed": true,
            }}),
            summary: String::new(),
            citations: Vec::new(),
        };
        let digest = item_digest(&outcome);
        assert_eq!(digest["total"], 25);
        assert_eq!(digest["offset"], 5);
        assert_eq!(digest["has_more"], true);
        assert_eq!(digest["indexed"], true);
        assert_eq!(digest["items"].as_array().unwrap().len(), 20);
        assert_eq!(digest["items"][0]["rank"], 6);
        assert_eq!(digest["items"][0]["k_id"], 1);
        assert_eq!(digest["items"][19]["k_id"], 20);
    }
}
