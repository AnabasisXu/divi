//! prev — single-file MDict (.mdx) viewer.
//!
//! `prev dictionary.mdx` serves the dictionary's headwords and entries over
//! HTTP so they can be read in a browser (or behind a reverse proxy).
//!
//! Everything is in this one binary: the MDX v2 reader, the embedded web UI,
//! and the HTTP/WebSocket server.

mod ai;
mod mdict;
mod revlook;
mod text;

use actix_web::http::StatusCode;
use actix_web::web::Bytes;
use actix_web::{get, post, web, App, HttpRequest, HttpResponse, HttpServer, Responder};
use actix_ws::Message;
use ai::{AiConfig, AiError, AiStats, Candidate};
use futures_util::StreamExt;
use mdict::{load_resources, norm_res, open, Mdx, Resources};
use serde_json::{json, Value};
use std::collections::{HashSet, VecDeque};
use std::ffi::OsStr;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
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
            fingerprint,
        }
    }

    fn resources(&self) -> &Resources {
        self.resources.get_or_init(|| load_resources(&self.path))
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
    /// Last 32 AI queries, keyed by the trimmed description. FIFO, not LRU: a
    /// repeat of any recent query is a hit until 32 newer ones push it out.
    ai_cache: Mutex<VecDeque<(String, Vec<Candidate>)>>,
    /// Lexical index for the reverse dictionary, built on first use and
    /// dropped on reload. Empty means "not built yet".
    rev_index: Arc<Mutex<Option<Arc<revlook::Index>>>>,
    /// Ceiling on in-flight provider calls. An abandoned request keeps a
    /// blocking thread until the provider timeout, so the count is capped
    /// rather than queued.
    ai_slots: Arc<Semaphore>,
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
        .service(ai_find)
        .service(parser)
        .service(item)
        .service(lookup)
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
    let found = web::block(move || dict.mdx.suggest_page(&word, 0, PAGE_SIZE, false)).await;
    match found {
        Ok(Ok((hits, has_more))) => {
            HttpResponse::Ok().json(json!({"items": hits, "has_more": has_more}))
        }
        Ok(Err(e)) => index_error(e),
        Err(e) => index_error(e.to_string()),
    }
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

// ---------------------------------------------------------------- ai lookup

const AI_CACHE_ENTRIES: usize = 32;
/// Provider calls allowed at once. Also the number of blocking threads an
/// abandoned query can pin until the 15 s timeout.
const AI_SLOTS: usize = 8;
/// Upper bound on the wait for the provider's first message. The provider call
/// itself gives up after 15 s; this only covers a task that never reports.
const AI_FIRST_MSG_WAIT: Duration = Duration::from_secs(16);

/// One candidate plus the dictionary entry it resolved to, if any.
struct AiHit {
    word: String,
    gloss: String,
    dict: Option<usize>,
    k_id: Option<u32>,
}

/// What the blocking provider task sends to the response stream.
enum AiMsg {
    Candidate(AiHit),
    End {
        candidates: Vec<Candidate>,
        stats: Result<AiStats, AiError>,
    },
}

/// Exact, case-insensitive headword match against the first loaded dictionary.
///
/// The index is case-sensitive, so the candidate is tried as-is and in the
/// three common case shapes. Every attempt is a binary search: a miss costs the
/// same on a ten-thousand-word and a million-word dictionary, which the
/// filtered-page fallback could not promise.
fn resolve_candidate(dicts: &[Arc<Dict>], word: &str) -> (Option<usize>, Option<u32>) {
    let lower = word.to_lowercase();
    let title = title_case(&lower);
    let upper = word.to_uppercase();
    for dict in dicts {
        for form in [word, lower.as_str(), title.as_str(), upper.as_str()] {
            if let Some(k_id) = dict.mdx.find(form) {
                return (Some(dict.id), Some(k_id));
            }
        }
    }
    (None, None)
}

/// First character upper, the rest lower: the headword shape a provider is most
/// likely to return for a lowercase index entry.
fn title_case(word: &str) -> String {
    let mut chars = word.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars.as_str().to_lowercase().chars()).collect(),
        None => String::new(),
    }
}

fn cache_get(state: &AppState, key: &str) -> Option<Vec<Candidate>> {
    let cache = state.ai_cache.lock().unwrap_or_else(|e| e.into_inner());
    cache
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.clone())
}

fn cache_put(state: &AppState, key: String, candidates: Vec<Candidate>) {
    let mut cache = state.ai_cache.lock().unwrap_or_else(|e| e.into_inner());
    if cache.iter().any(|(k, _)| *k == key) {
        return;
    }
    if cache.len() >= AI_CACHE_ENTRIES {
        cache.pop_front();
    }
    cache.push_back((key, candidates));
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

fn candidate_event(word: String, gloss: String, hit: (Option<usize>, Option<u32>)) -> Bytes {
    sse_event(
        "candidate",
        json!({"word": word, "gloss": gloss, "dict": hit.0, "k_id": hit.1}),
    )
}

fn render_msg(msg: AiMsg, state: &AppState, description: &str) -> Bytes {
    match msg {
        AiMsg::Candidate(hit) => candidate_event(hit.word, hit.gloss, (hit.dict, hit.k_id)),
        AiMsg::End { candidates, stats } => match stats {
            Ok(stats) => {
                let count = candidates.len();
                cache_put(state, description.to_string(), candidates);
                sse_event(
                    "done",
                    json!({
                        "count": count,
                        "cached": false,
                        "ttft_ms": stats.ttft_ms,
                        "provider_ms": stats.provider_ms,
                    }),
                )
            }
            Err(error) => {
                let partial = !candidates.is_empty();
                sse_event(
                    "error",
                    json!({"message": error.message(), "partial": partial}),
                )
            }
        },
    }
}

/// Blocking provider task: one call, one message per candidate, then the end.
/// Dropping the receiver only makes `send` fail; the stream still stops itself
/// at five candidates or at the provider timeout.
fn run_stream(
    cfg: AiConfig,
    description: &str,
    dicts: Vec<Arc<Dict>>,
    tx: mpsc::UnboundedSender<AiMsg>,
    mut seen: Vec<String>,
    mut candidates: Vec<Candidate>,
) {
    let result = ai::stream(&cfg, description, &mut |candidate| {
        // Recall already answered these spellings; the list stays five long.
        let key = revlook::headword_key(&candidate.word);
        if candidates.len() >= 5 || seen.contains(&key) {
            return;
        }
        seen.push(key);
        let hit = resolve_candidate(&dicts, &candidate.word);
        let _ = tx.send(AiMsg::Candidate(AiHit {
            word: candidate.word.clone(),
            gloss: candidate.gloss.clone(),
            dict: hit.0,
            k_id: hit.1,
        }));
        candidates.push(candidate);
    });
    let _ = tx.send(AiMsg::End {
        candidates,
        stats: result,
    });
}

/// Cache hit: replay every candidate at once, then `done` with `ttft_ms` 0.
async fn cached_response(state: &web::Data<AppState>, candidates: Vec<Candidate>) -> HttpResponse {
    let dicts = state.dicts.clone();
    let resolved = web::block(move || {
        candidates
            .into_iter()
            .map(|c| {
                let hit = resolve_candidate(&dicts, &c.word);
                (c.word, c.gloss, hit)
            })
            .collect::<Vec<_>>()
    })
    .await;
    let Ok(resolved) = resolved else {
        return HttpResponse::InternalServerError().json(json!({"error": "ai lookup failed"}));
    };
    let count = resolved.len();
    let mut events: Vec<Result<Bytes, actix_web::Error>> = resolved
        .into_iter()
        .map(|(word, gloss, hit)| Ok(candidate_event(word, gloss, hit)))
        .collect();
    events.push(Ok(sse_event(
        "done",
        json!({"count": count, "cached": true, "ttft_ms": 0, "provider_ms": 0}),
    )));
    sse_response(futures_util::stream::iter(events))
}

/// Streaming reply: `first` is already in hand, the rest arrive over `rx`. Each
/// message becomes one chunk, so nothing waits for the whole provider reply.
fn live_response(
    state: web::Data<AppState>,
    description: String,
    rx: mpsc::UnboundedReceiver<AiMsg>,
    first: AiMsg,
) -> HttpResponse {
    let stream = futures_util::stream::unfold((rx, Some(first)), move |(mut rx, first)| {
        let state = state.clone();
        let description = description.clone();
        async move {
            let msg = match first {
                Some(msg) => msg,
                None => rx.recv().await?,
            };
            let bytes = render_msg(msg, &state, &description);
            Some((Ok::<Bytes, actix_web::Error>(bytes), (rx, None)))
        }
    });
    sse_response(stream)
}

/// Above this BM25 score the local answer is good enough to skip the provider.
/// Taken from the 60-case set: at 25, 38% of queries answer without a model at
/// 74% top-1 and 87% top-5 precision; below it the model still adds value.
const SKIP_PROVIDER_SCORE: f32 = 25.0;

/// Local recall: build the index once, then score. Both steps run on the
/// blocking pool; the index is a linear scan over a few thousand entries.
async fn rev_search(state: &web::Data<AppState>, q: &str) -> Vec<revlook::Hit> {
    let cached = state
        .rev_index
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let index = match cached {
        Some(index) => index,
        None => {
            let dicts = state.dicts.clone();
            let Ok(built) = web::block(move || rev_index(&dicts)).await else {
                return Vec::new();
            };
            let built = Arc::new(built);
            *state.rev_index.lock().unwrap_or_else(|e| e.into_inner()) = Some(built.clone());
            built
        }
    };
    let query = q.to_string();
    web::block(move || index.search(&query, 5))
        .await
        .unwrap_or_default()
}

/// A completed answer that never touched the provider: every event is known up
/// front, so they go out as one stream of ready bytes.
fn ready_response(events: Vec<Result<Bytes, actix_web::Error>>) -> HttpResponse {
    sse_response(futures_util::stream::iter(events))
}

/// Reverse lookup: a Chinese description in, up to five English candidates out,
/// each forwarded as soon as it parses.
#[post("/api/ai/find")]
async fn ai_find(body: web::Json<Value>, state: web::Data<AppState>) -> HttpResponse {
    let q = body.get("q").and_then(Value::as_str).unwrap_or("").trim();
    let len = q.chars().count();
    if len == 0 || len > 200 {
        return HttpResponse::BadRequest().json(json!({"error": "q must be 1 to 200 characters"}));
    }
    if let Some(candidates) = cache_get(&state, q) {
        return cached_response(&state, candidates).await;
    }

    // Local recall needs no provider: its hits are real entries, so they are
    // worth sending even when the model is not configured.
    let hits = rev_search(&state, q).await;
    let cfg = AiConfig::from_env();
    let strong = hits.first().is_some_and(|hit| hit.score >= SKIP_PROVIDER_SCORE);
    if strong || (cfg.is_none() && !hits.is_empty()) {
        let mut events: Vec<Result<Bytes, actix_web::Error>> = hits
            .iter()
            .map(|hit| {
                Ok(candidate_event(
                    hit.word.clone(),
                    String::new(),
                    (Some(hit.dict as usize), Some(hit.k_id)),
                ))
            })
            .collect();
        events.push(Ok(sse_event(
            "done",
            json!({"count": hits.len(), "cached": false, "ttft_ms": 0, "provider_ms": 0}),
        )));
        return ready_response(events);
    }
    let Some(cfg) = cfg else {
        return HttpResponse::ServiceUnavailable()
            .json(json!({"error": AiError::NotConfigured.message()}));
    };
    // A cache hit is cheap and skipped the cap on purpose; a provider call is
    // not, and an abandoned one holds its thread until the timeout.
    let Ok(permit) = state.ai_slots.clone().try_acquire_owned() else {
        return HttpResponse::TooManyRequests().json(json!({"error": "too many ai requests"}));
    };

    let (tx, mut rx) = mpsc::unbounded_channel();
    // Recall goes out first, then the model fills the rest. Three recall slots
    // leave two for wording the index cannot match; anything the model repeats
    // is dropped, and both lists share one cache entry.
    let mut seen = Vec::with_capacity(3);
    let mut seeded = Vec::with_capacity(3);
    for hit in hits.iter().take(3) {
        seen.push(revlook::headword_key(&hit.word));
        seeded.push(Candidate { word: hit.word.clone(), gloss: String::new() });
        let _ = tx.send(AiMsg::Candidate(AiHit {
            word: hit.word.clone(),
            gloss: String::new(),
            dict: Some(hit.dict as usize),
            k_id: Some(hit.k_id),
        }));
    }
    let dicts = state.dicts.clone();
    let description = q.to_string();
    let task_cfg = AiConfig {
        url: cfg.url,
        model: cfg.model,
        key: cfg.key,
        reasoning: cfg.reasoning,
    };
    let task_description = description.clone();
    // `web::block` starts the blocking closure at once; the join handle is not
    // awaited because the channel carries every result. The permit lives in the
    // closure, so it is released when the provider call really ends.
    let _ = web::block(move || {
        let _permit = permit;
        run_stream(task_cfg, &task_description, dicts, tx, seen, seeded);
    });

    // Nothing has been written yet, so the first message still decides between
    // a status code (provider unreachable) and a stream.
    let first = match actix_web::rt::time::timeout(AI_FIRST_MSG_WAIT, rx.recv()).await {
        Ok(Some(msg)) => msg,
        Ok(None) => {
            return HttpResponse::InternalServerError().json(json!({"error": "ai task failed"}))
        }
        Err(_) => return error_only_response(AiError::Timeout),
    };
    match first {
        AiMsg::End {
            stats: Err(error), ..
        } if error.unreachable() => {
            HttpResponse::BadGateway().json(json!({"error": error.message()}))
        }
        msg => live_response(state, description, rx, msg),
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

const RPC_METHODS: [(&str, RpcHandler); 6] = [
    ("suggest_words", rpc_suggest_words),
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
    let (hits, has_more) = dict.mdx.suggest_page(q, offset, PAGE_SIZE, desc)?;
    let items: Vec<[Value; 2]> = hits.into_iter().map(|(w, k)| [json!(w), json!(k)]).collect();
    Ok(json!({"items": items, "has_more": has_more}))
}

/// Union search: one query against every loaded dictionary. Only lookups make
/// sense without a dictionary, so the other methods keep requiring one.
fn rpc_union(state: &AppState, method: &str, params: &Value) -> Result<Value, String> {
    match method {
        "suggest_words" => rpc_suggest_union(state, params),
        _ => Err("union mode only serves suggest_words".to_string()),
    }
}

fn rpc_suggest_union(state: &AppState, params: &Value) -> Result<Value, String> {
    // An empty query is the browse case: each dictionary's first page, merged.
    // Taking one page per dictionary keeps this a PAGE_SIZE x dicts sort, not a
    // merge of every headword.
    let q = param_str(params, 0).trim();
    let desc = param_bool(params, 2);
    let mut items = Vec::new();
    let mut failed = Vec::new();
    for dict in &state.dicts {
        // One unreadable dictionary (an unsupported compression, a damaged
        // block) must not take the whole union down; it is reported instead.
        match dict.mdx.suggest_page(q, 0, PAGE_SIZE, desc) {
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

/// Dump every entry as JSONL, one object per line: dict, k_id, word, text.
/// Feeds the offline reverse-lookup corpus build; the server never calls it.
fn export_text(dicts: &[Arc<Dict>], out: &Path) -> std::io::Result<()> {
    use std::io::{BufWriter, Write};

    let mut sink: Box<dyn Write> = if out == Path::new("-") {
        Box::new(std::io::stdout().lock())
    } else {
        Box::new(BufWriter::new(fs::File::create(out)?))
    };
    let (mut kept, mut blank, mut failed) = (0u64, 0u64, 0u64);
    for dict in dicts {
        for k_id in 0..dict.mdx.count() as u32 {
            let Ok(Some(word)) = dict.mdx.word(k_id) else {
                failed += 1;
                continue;
            };
            let text = dict
                .mdx
                .text(k_id)
                .ok()
                .flatten()
                .map(|body| text::plain(&body))
                .unwrap_or_default();
            if text.trim().is_empty() {
                blank += 1;
                continue;
            }
            let line = json!({"dict": dict.name, "k_id": k_id, "word": word, "text": text});
            writeln!(sink, "{line}")?;
            kept += 1;
        }
    }
    sink.flush()?;
    eprintln!(
        "prev: exported {kept} entries ({blank} without text, {failed} unreadable) to {}",
        out.display()
    );
    Ok(())
}

/// Entries the reverse dictionary can answer with: a Latin headword and a
/// readable body. Chinese headwords are skipped because the answer must be an
/// English word.
fn rev_index(dicts: &[Arc<Dict>]) -> revlook::Index {
    let mut rows = Vec::new();
    for dict in dicts {
        for k_id in 0..dict.mdx.count() as u32 {
            let Ok(Some(word)) = dict.mdx.word(k_id) else {
                continue;
            };
            let latin = word.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
                && !word.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c));
            if !latin {
                continue;
            }
            let Some(body) = dict.mdx.text(k_id).ok().flatten() else {
                continue;
            };
            let text = text::plain(&body);
            // Pinyin index pages carry synthetic Latin keys like "zrxb".
            if text.trim().is_empty() || text.contains("拼音首字母") {
                continue;
            }
            rows.push((dict.id as u32, k_id, word.to_string(), text));
        }
    }
    revlook::Index::build(rows)
}

/// Score one query per line from FILE ("-" for stdin) and print one JSON line
/// per query. Used by tools/rev_eval.py to score the shipped index.
fn rev_queries(dicts: &[Arc<Dict>], path: &Path) -> std::io::Result<()> {
    use std::io::{BufRead, BufReader, Write};

    let reader: Box<dyn BufRead> = if path == Path::new("-") {
        Box::new(BufReader::new(std::io::stdin()))
    } else {
        Box::new(BufReader::new(fs::File::open(path)?))
    };
    let index = rev_index(dicts);
    eprintln!("prev: indexed {} entries", index.len());
    let mut out = std::io::stdout().lock();
    for line in reader.lines() {
        let query = line?;
        let hits: Vec<Value> = index
            .search(&query, 5)
            .into_iter()
            .map(|hit| json!({"word": hit.word, "dict": hit.dict, "k_id": hit.k_id, "score": hit.score}))
            .collect();
        writeln!(out, "{}", json!({"query": query, "hits": hits}))?;
    }
    out.flush()
}

fn help() -> ! {
    println!(
        "prev — single-file MDict (.mdx) viewer\n\
         \n\
         usage: prev <path>... [-g GROUP]... [--port N] [--base PATH]\n\
         \n\
         \x20 <path>          .mdx file, or a directory searched for *.mdx\n\
         \x20 -g, --group NAME add the paths listed in NAME.txt\n\
         \x20 --export-text FILE  write every entry as JSONL and exit (- for stdout)\n\
         \x20 --rev-query FILE  score queries against the local index, one per line (- for stdin)\n\
         \x20 --port N        listen port on 127.0.0.1 (default 3030)\n\
         \x20 --base PATH     public mount prefix (default /mdx-preview)\n\
         \x20 -h, --help      show this help\n\
         \x20 -V, --version   print the version\n\
         \n\
         groups: NAME.txt under $PREVIEW_GROUP_DIR, else %APPDATA%\\prev\\groups\n\
         (POSIX: $XDG_CONFIG_HOME/prev/groups); one path per line, # comments,\n\
         relative paths resolve against the group file. -g repeats.\n\
         env: PREVIEW_BASE is the default when --base is absent"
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

#[actix_web::main]
async fn main() -> std::io::Result<()> {
    let mut inputs: Vec<String> = Vec::new();
    let mut groups: Vec<String> = Vec::new();
    let mut port: u16 = 3030;
    let mut base = std::env::var("PREVIEW_BASE").unwrap_or_else(|_| "/mdx-preview".into());
    let mut export_path: Option<PathBuf> = None;
    let mut rev_query: Option<PathBuf> = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--port" | "-p" => {
                port = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or_else(|| usage())
            }
            "--base" | "-b" => base = args.next().unwrap_or_else(|| usage()),
            "--group" | "-g" => groups.push(args.next().unwrap_or_else(|| usage())),
            "--export-text" => {
                export_path = Some(PathBuf::from(args.next().unwrap_or_else(|| usage())))
            }
            "--rev-query" => rev_query = Some(PathBuf::from(args.next().unwrap_or_else(|| usage()))),
            "--help" | "-h" => help(),
            "--version" | "-V" => version(),
            _ => inputs.push(a),
        }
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

    if let Some(path) = export_path.as_deref() {
        if let Err(e) = export_text(&dicts, path) {
            eprintln!("prev: export failed: {e}");
            std::process::exit(1);
        }
        return Ok(());
    }

    if let Some(path) = rev_query.as_deref() {
        if let Err(e) = rev_queries(&dicts, path) {
            eprintln!("prev: rev-query failed: {e}");
            std::process::exit(1);
        }
        return Ok(());
    }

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
        ai_cache: Mutex::new(VecDeque::new()),
        rev_index: Arc::new(Mutex::new(None)),
        ai_slots: Arc::new(Semaphore::new(AI_SLOTS)),
    });
    // A reloaded dictionary invalidates the recall index; the next query
    // rebuilds it once.
    {
        let mut reloads = state.tx.subscribe();
        let index = state.rev_index.clone();
        actix_web::rt::spawn(async move {
            while let Ok(event) = reloads.recv().await {
                if event.contains("\"reload\"") {
                    *index.lock().unwrap_or_else(|e| e.into_inner()) = None;
                }
            }
        });
    }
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
}
