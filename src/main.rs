//! divi — single-file MDict (.mdx) viewer.
//!
//! `divi dictionary.mdx` serves the dictionary's headwords and entries over
//! HTTP so they can be read in a browser (or behind a reverse proxy).
//!
//! Everything is in this one binary: the MDX v2 reader, the embedded web UI,
//! and the HTTP/WebSocket server.

mod ai;
mod aitools;
mod cache;
mod chat;
mod cli;
mod config;
mod dict;
mod gloss;
mod log;
mod mdict;
mod reverse;
mod state;
mod term_render;
mod text;

use actix_web::http::StatusCode;
use actix_web::{get, web, App, HttpRequest, HttpResponse, HttpServer, Responder};
use actix_ws::Message;
use ai::AiConfig;
use dict::{is_hot_reloadable, Dict, ResourceLookup};
use futures_util::StreamExt;
use mdict::open;
use serde_json::{json, Value};
use state::AppState;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use tokio::sync::{broadcast, Semaphore};

const INDEX_HTML: &str = include_str!("static/index.html");
const ITEM_HTML: &str = include_str!("static/item.html");
const SITE_CSS: &str = include_str!("static/site.css");
const UTILS_JS: &str = include_str!("static/utils.js");

// Public mount prefix, e.g. "/divi"; empty means site root.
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

/// Accept both `/divi` and `divi/`; `/` and `""` mean site root.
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

/// Headwords per `suggest_words` page; the client pages by this step.
const PAGE_SIZE: usize = 20;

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

/// The shell page is base-agnostic: links are relative and the mount prefix is
/// injected once as `DIVI_MOUNT`, so no string rewriting of the assets.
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
        .service(chat::ai_chat)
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
        // The headword comes from the dictionary, so it is data like the body.
        .replace("{title}", &escape_html(title))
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
                "attachment; filename=\"divi-export.html\"; filename*=UTF-8''{}",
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
        let ids = dict.mdx.matching_ids(q, desc, regex)?;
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

/// Positional RPC parameters. A missing or mistyped value is an error that
/// names the method, instead of silently becoming a different query.
struct Params<'a> {
    method: &'a str,
    values: &'a Value,
}

impl<'a> Params<'a> {
    fn new(method: &'a str, values: &'a Value) -> Self {
        Self { method, values }
    }

    fn text(&self, at: usize) -> Result<&'a str, String> {
        self.values
            .get(at)
            .and_then(Value::as_str)
            .ok_or_else(|| format!("{}: parameter {at} must be a string", self.method))
    }

    fn number(&self, at: usize) -> Result<usize, String> {
        self.values
            .get(at)
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .ok_or_else(|| {
                format!("{}: parameter {at} must be a non-negative integer", self.method)
            })
    }

    fn number_or(&self, at: usize, default: usize) -> Result<usize, String> {
        match self.values.get(at) {
            Some(_) => self.number(at),
            None => Ok(default),
        }
    }

    fn flag_or(&self, at: usize, default: bool) -> Result<bool, String> {
        match self.values.get(at) {
            None => Ok(default),
            Some(value) => value
                .as_bool()
                .ok_or_else(|| format!("{}: parameter {at} must be a boolean", self.method)),
        }
    }

    fn value(&self, at: usize) -> Result<Value, String> {
        self.values
            .get(at)
            .cloned()
            .ok_or_else(|| format!("{}: missing parameter {at}", self.method))
    }
}

fn rpc_suggest_words(_: &AppState, dict: &Dict, params: &Value) -> Result<Value, String> {
    let p = Params::new("suggest_words", params);
    let q = p.text(0)?;
    let offset = p.number_or(1, 0)?;
    let desc = p.flag_or(2, false)?;
    let regex = p.flag_or(3, false)?;
    let (hits, has_more) = dict.mdx.suggest_page(q, offset, PAGE_SIZE, desc, regex)?;
    let items: Vec<[Value; 2]> = hits.into_iter().map(|(w, k)| [json!(w), json!(k)]).collect();
    Ok(json!({"items": items, "has_more": has_more}))
}

/// Total hits for the status bar. A separate method keeps paging O(page) while
/// the count is the one full-index scan the search UI needs.
fn rpc_count_words(_: &AppState, dict: &Dict, params: &Value) -> Result<Value, String> {
    let p = Params::new("count_words", params);
    let q = p.text(0)?;
    let regex = p.flag_or(1, false)?;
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
    let p = Params::new("suggest_words", params);
    let q = p.text(0)?.trim();
    let desc = p.flag_or(2, false)?;
    let regex = p.flag_or(3, false)?;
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
    let p = Params::new("count_words", params);
    let q = p.text(0)?;
    let regex = p.flag_or(1, false)?;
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
    let k = Params::new("load_text", params).number(0)? as u32;
    Ok(json!(dict.mdx.text(k)?.unwrap_or_default()))
}

fn rpc_random(_: &AppState, dict: &Dict, params: &Value) -> Result<Value, String> {
    let _ = params;
    let n = dict.mdx.entry_count()?;
    let (word, k_id) = dict
        .mdx
        .entry_at(rand_index(n))?
        .ok_or("dictionary has no entries")?;
    Ok(json!({"word": word, "k_id": k_id}))
}

fn rpc_initials(_: &AppState, dict: &Dict, params: &Value) -> Result<Value, String> {
    let count = Params::new("initials", params).number_or(0, 64)?;
    Ok(json!(dict.mdx.anchors(count)?))
}

fn rpc_jump(_: &AppState, dict: &Dict, params: &Value) -> Result<Value, String> {
    let p = Params::new("jump", params);
    let at = p.number(0)?;
    let desc = p.flag_or(1, false)?;
    let n = dict.mdx.entry_count()?;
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
    let k = Params::new("redirect", params).value(0)?;
    let _ = state.tx.send(
        json!({"event": "redirect", "dict": dict.id, "params": [k]}).to_string(),
    );
    Ok(Value::Null)
}

fn help(explicit: Option<&Path>) -> ! {
    // `--help` exits before the loop reaches a later `--ai-config`, so scan
    // the raw arguments for it; the printed path must match what would load.
    let explicit = explicit.map(Path::to_path_buf).or_else(|| {
        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            if arg == "--ai-config" {
                return args.next().map(PathBuf::from);
            }
        }
        None
    });
    let (config_path, origin) = if let Some(path) = explicit {
        (path.to_path_buf(), "from --ai-config")
    } else if let Some(path) = std::env::var_os("DIVI_AI_CONFIG") {
        (PathBuf::from(path), "from $DIVI_AI_CONFIG")
    } else {
        (
            default_ai_config().unwrap_or_else(|| user_config_dir().join("divi").join("divi.yml")),
            "default",
        )
    };
    let state = if config_path.is_file() { "found" } else { "missing" };
    println!(
        "divi — single-file MDict (.mdx) viewer\n\
         \n\
         usage: divi [WORD] [-g GROUP]... [-d QUESTION] [--gloss TERMS] [OPTIONS]\n\
         \n\
         \x20 divi                       serve the dictionaries from DIVI_GROUP\n\
         \x20 divi WORD                  look the word up and print the entry\n\
         \x20 divi WORD PATH...          look the word up in these dictionaries\n\
         \x20 divi -d QUESTION           ask the dictionaries in plain language\n\
         \x20 divi -s A,B --gloss C   rank headwords by meaning\n\
         \x20 divi service [OPTIONS]  serve the dictionaries; no word lookup\n\
         \x20 divi dir/ file.mdx        serve these instead of DIVI_GROUP\n\
         \n\
         \x20 -g, --group NAME   load this group: a groups: entry in the config,\n\
         \x20                    a group file, a NAME.txt under $DIVI_GROUP_DIR,\n\
         \x20                    or a dictionary name\n\
         \x20 -d, --define TEXT  question for the AI loop; answer on stdout,\n\
         \x20                    tool rows and citations on stderr\n\
         \x20 -s, --gloss A,B    one concept, comma-separated alternatives;\n\
         \x20                    concepts are ANDed. Repeatable, no provider\n\
         \x20 --head WORD        a word the user named; ranks headwords using it\n\
         \x20 -n N               print N hits (default 5)\n\
         \x20 --json             one machine-readable object\n\
         \x20 --color            force ANSI colour on stdout\n\
         \x20 --no-color         plain text; also honours $NO_COLOR\n\
         \x20 --ai-config FILE   read this YAML config instead\n\
         \x20 --port N           listen port on 127.0.0.1 (default 3030)\n\
         \x20 --base PATH        public mount prefix (default /divi)\n\
         \x20                    $DIVI_BASE supplies the default\n\
         \x20 -h, --help         show this help\n\
         \x20 -V, --version      print the version\n\
         \n\
         \x20 config file: {} ({state}, {origin})\n\
         \x20 --ai-config FILE or $DIVI_AI_CONFIG overrides this path.\n\
         \x20 dicts: is the search path (directories load every .mdx below\n\
         \x20 them) and group: names the groups: entry to load. A group entry\n\
         \x20 may be a bare file name or a relative path; it is searched below\n\
         \x20 every dicts: root. Windows \\ and / both work. In ai:, write\n\
         \x20 key: ${{NAME}}; ${{NAME}} comes from the environment, then from\n\
         \x20 $DIVI_SECRETS, ~/.secrets/env or ~/.config/divi/secrets.env",
        config_path.display()
    );
    std::process::exit(0);
}

fn version() -> ! {
    println!("divi {} (built {})", env!("CARGO_PKG_VERSION"), env!("DIVI_BUILD_TIME"));
    std::process::exit(0);
}

fn usage() -> ! {
    eprintln!("divi: invalid arguments; try --help");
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

/// `--gloss`: print the ranked answer and exit. The plan and the ranking are
/// the only inputs, so the same command always shows the same answer.
/// `divi WORD`: show the entry for a headword, straight from the dictionaries.
/// No provider, no index. Exact headwords first, then prefix matches, and the
/// output is the same shape as `--gloss` hits minus the plan lines.
fn run_lookup(dicts: &[Arc<Dict>], word: &str, as_json: bool, color: bool) -> i32 {
    let needle = word.trim();
    if needle.is_empty() {
        eprintln!("divi: empty word");
        return 2;
    }
    let mut hits: Vec<(usize, u32, String)> = Vec::new();
    for dict in dicts {
        // Exact match first: `find` tries the case variants internally.
        if let Some(k_id) = dict.mdx.find(needle) {
            if let Some(head) = dict.mdx.word(k_id).ok().flatten() {
                if gloss::raw_body(dict, k_id).is_some() {
                    hits.push((dict.id, k_id, head.to_string()));
                }
            }
        }
        if let Ok(rows) = dict.mdx.search_prefix(needle, 3) {
            for (head, k_id) in rows {
                if hits.iter().any(|(d, k, _)| *d == dict.id && *k == k_id) {
                    continue;
                }
                if gloss::raw_body(dict, k_id).is_some() {
                    hits.push((dict.id, k_id, head));
                }
            }
        }
    }

    // The dictionary stylesheet is loaded once per dictionary and reused for
    // every hit; a lookup with five hits should not parse the same CSS five
    // times.
    let mut tables: HashMap<usize, Arc<term_render::StyleTable>> = HashMap::new();
    let bodies: Vec<(usize, u32, String, String, Arc<term_render::StyleTable>)> = hits
        .into_iter()
        .map(|(dict, k_id, head)| {
            let html = gloss::raw_body(&dicts[dict], k_id).unwrap_or_default();
            let table = style_table_for(&dicts[dict], &html, &mut tables);
            // Inline `<style>` belongs to this entry, so layer it after the
            // dictionary-level sheet the cache holds.
            let table = term_render::entry_style(&table, &html)
                .map(Arc::new)
                .unwrap_or(table);
            (dict, k_id, head, html, table)
        })
        .collect();

    if as_json {
        let items: Vec<Value> = bodies
            .iter()
            .map(|(dict, k_id, head, html, table)| {
                let body = drop_duplicate_headword(&term_render::render(html, table, false), head);
                json!({
                    "dict": dict,
                    "dict_name": dicts[*dict].name,
                    "k_id": k_id,
                    "word": head,
                    "body": body,
                })
            })
            .collect();
        println!("{}", json!({"query": needle, "items": items}));
        return 0;
    }
    if bodies.is_empty() {
        println!("divi: no entry matches {needle:?}");
        return 1;
    }
    for (i, (dict, _, head, html, table)) in bodies.iter().enumerate() {
        let body = drop_duplicate_headword(&term_render::render(html, table, color), head);
        print_hit_header(i + 1, head, &dicts[*dict].name, color);
        for line in body.lines() {
            if line.trim().is_empty() {
                println!();
            } else {
                println!("   {line}");
            }
        }
        if i + 1 < bodies.len() {
            println!();
        }
    }
    0
}

/// Hit header: number and dictionary name recede, the headword is the accent a
/// reader scans for. Plain text keeps the exact old shape.
fn print_hit_header(number: usize, head: &str, dict_name: &str, color: bool) {
    if color {
        println!(
            "\x1b[38;2;130;140;155m{number}.\x1b[0m \x1b[1;38;2;255;200;40m{head}\x1b[0m  \x1b[38;2;130;140;155m[{dict_name}]\x1b[0m"
        );
    } else {
        println!("{number}. {head}  [{dict_name}]");
    }
}

/// Parse the stylesheet a dictionary links from its entries. Cached per
/// dictionary for the duration of one command; per-entry `<style>` blocks are
/// layered separately.
fn style_table_for(
    dict: &Dict,
    html: &str,
    cache: &mut HashMap<usize, Arc<term_render::StyleTable>>,
) -> Arc<term_render::StyleTable> {
    if let Some(table) = cache.get(&dict.id) {
        return Arc::clone(table);
    }
    let mut css = String::new();
    for href in term_render::linked_stylesheets(html) {
        if let ResourceLookup::Found(body) = dict.resource(&href) {
            css.push_str(&String::from_utf8_lossy(&body.bytes));
            css.push('\n');
        }
    }
    let table = Arc::new(term_render::StyleTable::parse(&css));
    cache.insert(dict.id, Arc::clone(&table));
    table
}

/// A dictionary often repeats the headword as the first body line. The hit
/// header already shows it, so drop the duplicate. The first line may carry
/// ANSI colour, which never belongs to the visible text.
fn drop_duplicate_headword(body: &str, head: &str) -> String {
    let mut lines = body.lines();
    match lines.next() {
        Some(first) if visible_text(first).trim() == head.trim() => {
            lines.collect::<Vec<_>>().join("\n")
        }
        _ => body.to_string(),
    }
}

fn visible_text(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            // Skip CSI: ESC [ params final. The '[' itself is in the final-byte
            // range, so it must be consumed before looking for the terminator.
            let mut in_body = false;
            for c in chars.by_ref() {
                if !in_body {
                    if c == '[' {
                        in_body = true;
                    }
                    continue;
                }
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

fn run_reverse(
    dicts: &[Arc<Dict>],
    plan: reverse::Plan,
    origin: Option<&str>,
    limit: usize,
    as_json: bool,
    color: bool,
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
        println!("divi: plan {origin}");
    }
    if !answer.indexed {
        println!("divi: a dictionary has no gloss index and was skipped");
    }
    if answer.hits.is_empty() {
        println!("divi: no entry matched all {} groups", plan.groups.len());
        return;
    }
    println!(
        "divi: {} hit(s) after reading {} bodies, {} groups, {} ms{}",
        answer.hits.len(),
        answer.verified,
        plan.groups.len(),
        started.elapsed().as_millis(),
        if answer.complete { "" } else { ", partial" }
    );
    for (i, hit) in answer.hits.iter().enumerate() {
        print_hit_header(i + 1, &hit.word, &dicts[hit.dict].name, color);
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
    if let Some(dir) = std::env::var_os("DIVI_GROUP_DIR") {
        return PathBuf::from(dir);
    }
    if let Some(appdata) = std::env::var_os("APPDATA") {
        return PathBuf::from(appdata).join("divi").join("groups");
    }
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            // HOME on POSIX, USERPROFILE on Windows.
            PathBuf::from(
                std::env::var_os("HOME")
                    .or_else(|| std::env::var_os("USERPROFILE"))
                    .unwrap_or_default(),
            )
            .join(".config")
        });
    base.join("divi").join("groups")
}

/// One group: a name defined in the config file, an existing file, `NAME.txt`
/// under `group_dir()`, or a single dictionary name resolved under the
/// configured dictionary directories. Config groups come first, so
/// `DIVI_GROUP=成语` selects the list, not a file with that name.
fn load_group(
    spec: &str,
    dict_dirs: &[PathBuf],
    config_groups: &std::collections::BTreeMap<String, Vec<String>>,
    finder: &mut Finder,
) -> Result<Vec<String>, String> {
    if let Some(paths) = config_groups.get(spec) {
        // A bare name in a group is resolved under the dictionary search path.
        return Ok(resolve_inputs(paths.clone(), dict_dirs, finder));
    }
    let direct = PathBuf::from(spec);
    let file = if direct.is_file() {
        direct
    } else {
        let dir = group_dir();
        let named = dir.join(format!("{spec}.txt"));
        if !named.is_file() {
            if let Some(hit) = resolve_inputs(vec![spec.to_string()], dict_dirs, finder)
                .into_iter()
                .find(|path| Path::new(path).is_file())
            {
                return Ok(vec![hit]);
            }
            return Err(missing_group(spec, &dir, config_groups));
        }
        named
    };
    let text = fs::read_to_string(&file).map_err(|e| format!("{}: {e}", file.display()))?;
    let base = file.parent().unwrap_or_else(|| Path::new("."));
    Ok(parse_group(&text, base))
}

/// One path per line, `#` starts a comment, blanks are skipped. A relative
/// path that exists next to the group file resolves against the group file;
/// otherwise it stays raw for the `dicts:` search path.
fn parse_group(text: &str, base: &Path) -> Vec<String> {
    text.lines()
        .map(|line| line.split('#').next().unwrap_or("").trim())
        .filter(|line| !line.is_empty())
        .map(|line| {
            let line = crate::config::path_text(line);
            let path = PathBuf::from(&line);
            let joined = base.join(&path);
            if !path.is_absolute() && joined.exists() {
                joined.to_string_lossy().into_owned()
            } else {
                line
            }
        })
        .collect()
}

fn missing_group(
    spec: &str,
    dir: &Path,
    config_groups: &std::collections::BTreeMap<String, Vec<String>>,
) -> String {
    let mut names: Vec<String> = config_groups.keys().cloned().collect();
    names.extend(
        fs::read_dir(dir)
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
            }),
    );
    names.sort();
    names.dedup();
    if names.is_empty() {
        format!("unknown group {spec:?}: no groups configured, no group files in {}", dir.display())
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
    let mut dirs = Vec::new();
    walk_tree(dir, out, &mut dirs);
}

/// Every `.mdx` and every directory below `dir`, in sorted order. Symlinks are
/// skipped so a directory loop cannot hang the walk.
fn walk_tree(dir: &Path, files: &mut Vec<PathBuf>, dirs: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    children.sort();
    for child in children {
        let Ok(meta) = fs::symlink_metadata(&child) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            dirs.push(child.clone());
            walk_tree(&child, files, dirs);
        } else if is_mdx(&child) {
            files.push(child);
        }
    }
}

/// A positional that is not an existing path is looked up by name under the
/// configured directories, with or without the `.mdx` suffix. Explicit paths
/// are never rewritten, so a local file always wins over a configured name.
fn resolve_inputs(inputs: Vec<String>, dirs: &[PathBuf], finder: &mut Finder) -> Vec<String> {
    inputs
        .into_iter()
        .map(|input| {
            let input = crate::config::path_text(&input);
            if Path::new(&input).exists() {
                return input;
            }
            for dir in dirs {
                // A group entry may name a directory, which then loads every
                // dictionary below it.
                for candidate in [dir.join(&input), dir.join(format!("{input}.mdx"))] {
                    if candidate.exists() {
                        return candidate.to_string_lossy().into_owned();
                    }
                }
            }
            // Shorthand: a file name, or a relative sub-path, somewhere below
            // one of the `dicts:` roots. Searching only after the direct
            // candidates keeps explicit paths instant.
            for dir in dirs {
                if let Some(hit) = finder.find_under(dir, &input) {
                    return hit.to_string_lossy().into_owned();
                }
            }
            input
        })
        .collect()
}

/// Shorthand lookup below the `dicts:` roots. Walking a large tree is the
/// expensive part, so each root is listed once per run and reused for every
/// name that needs it.
struct Finder {
    /// Per `dicts:` root: the `.mdx` files and the directories below it.
    walked: HashMap<PathBuf, (Vec<PathBuf>, Vec<PathBuf>)>,
}

impl Finder {
    fn new() -> Finder {
        Finder {
            walked: HashMap::new(),
        }
    }

    /// The first `.mdx` below `root` whose path ends with the requested text,
    /// or whose file name matches it; failing that, the first directory that
    /// matches, so `10 百科/金融` works as a group entry too. Sorted traversal
    /// keeps the pick deterministic.
    fn find_under(&mut self, root: &Path, needle: &str) -> Option<PathBuf> {
        let needle = needle.trim_end_matches('/');
        if needle.is_empty() {
            return None;
        }
        let with_ext = (!needle.ends_with(".mdx")).then(|| format!("{needle}.mdx"));
        let (files, dirs) = self.walked.entry(root.to_path_buf()).or_insert_with(|| {
            let mut files = Vec::new();
            let mut dirs = Vec::new();
            walk_tree(root, &mut files, &mut dirs);
            files.sort();
            dirs.sort();
            (files, dirs)
        });
        let needle_lower = needle.to_lowercase();
        let ext_lower = with_ext.as_deref().map(str::to_lowercase);
        let matches = |path: &Path| {
            // Config text is slash-normalized, but Windows renders walked
            // paths with backslashes; compare in one form.
            let whole = path.to_string_lossy().replace('\\', "/").to_lowercase();
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().replace('\\', "/").to_lowercase())
                .unwrap_or_default();
            name == needle_lower
                || ext_lower.as_deref() == Some(name.as_str())
                || whole.ends_with(&format!("/{needle_lower}"))
                || ext_lower
                    .as_deref()
                    .is_some_and(|ext| whole.ends_with(&format!("/{ext}")))
        };
        files
            .iter()
            .find(|path| matches(path))
            .or_else(|| dirs.iter().find(|path| matches(path)))
            .cloned()
    }
}

/// Expand files and directories into one deterministic, deduplicated list.
fn discover(inputs: &[String]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for raw in inputs {
        let raw = crate::config::path_text(raw);
        let path = PathBuf::from(&raw);
        if !path.exists() {
            eprintln!("divi: no such file or directory: {raw}");
            std::process::exit(1);
        }
        if path.is_dir() {
            walk_dir(&path, &mut out);
        } else if is_mdx(&path) {
            out.push(path);
        } else {
            eprintln!("divi: not an .mdx file: {raw}");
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
                eprintln!("divi: file watch disabled: {e}");
                return;
            }
        };
        let mut seen = HashSet::new();
        for (dir, _) in &dirs {
            if seen.insert(dir.clone()) {
                if let Err(e) = watcher.watch(dir, RecursiveMode::Recursive) {
                    eprintln!("divi: cannot watch {}: {e}", dir.display());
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

/// `<config dir>`: `%APPDATA%` on Windows, `$XDG_CONFIG_HOME` or `~/.config`
/// on POSIX.
fn user_config_dir() -> PathBuf {
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let home = std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(PathBuf::from)
                .unwrap_or_default();
            std::env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".config"))
        })
}

/// The one config file. The explicit flag and `DIVI_AI_CONFIG` still win; the
/// default is `divi.yml` in the user config directory. Nothing else is
/// consulted: no working-directory file, no `/etc` copy, no legacy `ai.env`.
/// One path decides the endpoint that receives the key.
fn default_ai_config() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("DIVI_AI_CONFIG") {
        return Some(PathBuf::from(path));
    }
    let yaml = user_config_dir().join("divi").join("divi.yml");
    yaml.is_file().then_some(yaml)
}

#[actix_web::main]
async fn main() -> std::io::Result<()> {
    let mut inputs: Vec<String> = Vec::new();
    let mut groups: Vec<String> = Vec::new();
    let mut port: u16 = 3030;
    let mut base = std::env::var("DIVI_BASE").unwrap_or_else(|_| "/divi".into());
    let mut ai_config_path: Option<PathBuf> = None;
    let mut argv: Vec<String> = std::env::args().skip(1).collect();
    // `service` is the explicit way to say "serve, never look a word up".
    let service_mode = argv.first().map(String::as_str) == Some("service");
    if service_mode {
        argv.remove(0);
    }
    let mut args = argv.into_iter().peekable();
    let mut gloss_groups: Vec<Vec<String>> = Vec::new();
    let mut head_terms: Vec<String> = Vec::new();
    let mut describe: Option<String> = None;
    let mut limit: usize = 5;
    let mut json_out = false;
    let mut color_flag: Option<bool> = None;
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
            "--ai-config" => {
                ai_config_path = Some(PathBuf::from(args.next().unwrap_or_else(|| usage())))
            }
            "--help" | "-h" => help(ai_config_path.as_deref()),
            "--version" | "-V" => version(),
            // Words to look for, grouped by concept: the deterministic ranker.
            "--gloss" | "-s" => {
                gloss_groups.push(args.next().map(|raw| terms(&raw)).unwrap_or_default())
            }
            "--head" => head_terms.push(args.next().unwrap_or_else(|| usage())),
            "-n" => {
                limit = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .filter(|n: &usize| *n > 0)
                    .unwrap_or_else(|| usage())
            }
            // A question in plain language: the same loop the web panel runs.
            "-d" | "--define" => describe = Some(args.next().unwrap_or_else(|| usage())),
            "--json" => json_out = true,
            "--color" => color_flag = Some(true),
            "--no-color" => color_flag = Some(false),
            _ => inputs.push(a),
        }
    }
    // The shape follows the arguments. The resolver owns precedence and
    // conflicts, so the rest of `main` matches on one value.
    let mode = match cli::resolve_mode(
        service_mode,
        &inputs,
        describe.as_deref(),
        gloss_groups,
        head_terms,
        limit,
    ) {
        Ok(mode) => mode,
        Err(message) => {
            eprintln!("divi: {message}");
            std::process::exit(2);
        }
    };
    // A lookup keeps only the dictionary paths given on the command line; the
    // word itself is not a dictionary. Groups from the config still apply.
    let lookup_mode = matches!(&mode, cli::Mode::Lookup { .. });
    if let cli::Mode::Lookup { paths, .. } = &mode {
        inputs = paths.clone();
    }
    // Colour only reaches a terminal; a pipe keeps the plain shape that
    // scripts and `--json` read. `--color` / `--no-color` override.
    let color = color_flag.unwrap_or_else(|| {
        let term_ok = std::env::var("TERM")
            .map(|term| term != "dumb")
            .unwrap_or(true);
        std::env::var_os("NO_COLOR").is_none() && term_ok && std::io::stdout().is_terminal()
    });
    // The config file supplies the dictionary search path, so `divi` and
    // `divi -d ...` work from any directory once it is set. Its groups
    // let the user pick a subset instead of the whole directory.
    let default_config = default_ai_config();
    let config_path = ai_config_path.clone().or_else(|| default_config.clone());
    let base_config = match config::Config::read(default_config.as_deref()) {
        Ok(config) => config,
        Err(e) => {
            eprintln!("divi: {e}");
            std::process::exit(2);
        }
    };
    let explicit_config = ai_config_path
        .as_deref()
        .filter(|path| Some(*path) != default_config.as_deref());
    let config = match explicit_config {
        Some(path) => match config::Config::read(Some(path)) {
            Ok(over) => base_config.merge(over),
            Err(e) => {
                eprintln!("divi: {e}");
                std::process::exit(2);
            }
        },
        None => base_config,
    };
    let dict_dirs: Vec<PathBuf> = config.dicts.iter().map(PathBuf::from).collect();
    // An explicit path on the command line says exactly what to load, so the
    // configured `group:` only fills in when nothing was named. `-g` still
    // adds to whatever was named.
    if groups.is_empty() && inputs.is_empty() {
        groups = config
            .group
            .as_deref()
            .map(|raw| {
                std::env::split_paths(raw)
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
    }
    let mut finder = Finder::new();
    for spec in &groups {
        match load_group(spec, &dict_dirs, &config.groups, &mut finder) {
            Ok(paths) => inputs.extend(paths),
            Err(e) => {
                eprintln!("divi: {e}");
                std::process::exit(2);
            }
        }
    }
    if inputs.is_empty() && !lookup_mode {
        if dict_dirs.is_empty() {
            usage();
        }
        inputs = dict_dirs
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect();
    }
    let inputs = resolve_inputs(inputs, &dict_dirs, &mut finder);
    let base = normalize_base(&base);
    let files = discover(&inputs);
    if files.is_empty() {
        eprintln!("divi: no .mdx files found");
        std::process::exit(1);
    }

    let mut dicts: Vec<Arc<Dict>> = Vec::new();
    for path in files {
        match open(&path) {
            Ok(mdx) => {
                let id = dicts.len();
                dicts.push(Arc::new(Dict::new(id, path, mdx)));
            }
            Err(e) => eprintln!("divi: skipping {}: {e}", path.display()),
        }
    }
    if dicts.is_empty() {
        eprintln!("divi: no readable dictionaries");
        std::process::exit(1);
    }
    if dicts.iter().all(|d| d.mdx.count() == 0) {
        eprintln!("divi: no entries in {}", inputs.join(", "));
        std::process::exit(1);
    }
    let _ = BASE.set(base.clone());

    // A lookup prints just the entry: startup details would be noise on
    // stderr and break scripts that read the result. The server keeps them.
    let cli_mode = !matches!(&mode, cli::Mode::Serve);
    let banner = if dicts.len() == 1 {
        format!(
            "divi: {} headwords from {}",
            dicts[0].mdx.count(),
            dicts[0].path.display()
        )
    } else {
        let total: usize = dicts.iter().map(|d| d.mdx.count()).sum();
        format!("divi: {} dictionaries, {total} entries", dicts.len())
    };
    if !cli_mode {
        println!("{banner}");
    }

    let ai_path = config_path;
    let ai_config = match AiConfig::from_values(&config.ai, config.key_reference.as_deref()) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("divi: {error}");
            std::process::exit(2);
        }
    };
    if !cli_mode {
        if let Some(path) = ai_path.as_deref() {
            if ai_config.is_some() {
                println!("divi: AI config {}", path.display());
            }
        }
    }
    log::set_role(if cli_mode { "cli" } else { "web" });
    if !cli_mode {
        if let Some(path) = log::path_display() {
            println!("divi: log {path}");
        }
    }
    log::event("startup", json!({
        "version": env!("CARGO_PKG_VERSION"),
        "build": env!("DIVI_BUILD_TIME"),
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

    if let cli::Mode::Lookup { word, .. } = &mode {
        std::process::exit(run_lookup(&dicts, word, json_out, color));
    }

    if let cli::Mode::Ask(question) = &mode {
        let Some(cfg) = ai_config.clone() else {
            eprintln!("divi: ai provider not configured");
            std::process::exit(1);
        };
        let ok = chat::ask(
            &cfg,
            &dicts,
            question,
            json_out,
            &mut std::io::stdout(),
            &mut std::io::stderr(),
        );
        std::process::exit(if ok { 0 } else { 1 });
    }

    if let cli::Mode::Reverse(args) = &mode {
        // A search needs the body index; building it here keeps the reported
        // search time free of the build.
        for dict in &dicts {
            let _ = dict.gloss();
        }
        let plan = reverse::Plan {
            groups: args.groups.clone(),
            head: args.head.clone(),
        };
        run_reverse(&dicts, plan, None, args.limit, json_out, color);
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
            eprintln!("divi: cannot listen on 127.0.0.1:{port}: {e}");
            eprintln!("divi: another instance is probably using that port; try --port N");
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

    /// The headword is dictionary data. An entry titled `<b>x</b>` must show as
    /// text, the same way the export path already escapes it.
    #[test]
    fn entry_title_is_escaped() {
        let dicts = tiny();
        let html = render_item(&dicts[0], "a<b>&", "<p>x</p>");
        assert!(
            html.contains(r#"<h1 id="headword">a&lt;b&gt;&amp;</h1>"#),
            "{html}"
        );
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

    /// A group may be a dictionary name; that is how a subset loads without a
    /// group file.
    #[test]
    fn a_group_can_name_one_dictionary() {
        let dir = std::env::temp_dir().join(format!("divi-group-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tiny.mdx");
        let target = dir.join("成语词典.mdx");
        fs::copy(&fixture, &target).unwrap();

        let got = load_group("成语词典", std::slice::from_ref(&dir), &Default::default(), &mut Finder::new()).unwrap();
        assert_eq!(got, vec![target.to_string_lossy()]);
        let got = load_group("成语词典.mdx", std::slice::from_ref(&dir), &Default::default(), &mut Finder::new()).unwrap();
        assert_eq!(got, vec![target.to_string_lossy()]);
        assert!(load_group("no such word", std::slice::from_ref(&dir), &Default::default(), &mut Finder::new()).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bare_names_resolve_under_configured_dirs() {
        let dir = std::env::temp_dir().join(format!("divi-resolve-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tiny.mdx");
        let target = dir.join("bare name.mdx");
        fs::copy(&fixture, &target).unwrap();

        let resolved = resolve_inputs(
            vec![
                "bare name".to_string(),
                "bare name.mdx".to_string(),
                "missing name".to_string(),
            ],
            std::slice::from_ref(&dir),
            &mut Finder::new(),
        );
        assert_eq!(resolved[0], target.to_string_lossy());
        assert_eq!(resolved[1], target.to_string_lossy());
        assert_eq!(resolved[2], "missing name");

        // A group entry may name a directory below the search path.
        let subdir = dir.join("sub dir");
        fs::create_dir_all(&subdir).unwrap();
        let got = resolve_inputs(
            vec!["sub dir".to_string()],
            std::slice::from_ref(&dir),
            &mut Finder::new(),
        );
        assert_eq!(got, vec![subdir.to_string_lossy()]);

        // An explicit path is used as given, never searched.
        let explicit = target.to_string_lossy().into_owned();
        assert_eq!(
            resolve_inputs(vec![explicit.clone()], &[], &mut Finder::new()),
            vec![explicit]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn shorthand_names_resolve_below_a_dict_root() {
        let dir = std::env::temp_dir().join(format!("divi-short-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let nested = dir.join("7 成语典故").join("00 反查");
        fs::create_dir_all(&nested).unwrap();
        let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tiny.mdx");
        let target = nested.join("反查成语典.mdx");
        fs::copy(&fixture, &target).unwrap();

        // Bare file name, a path from the root, and a middle segment all find
        // the nested dictionary.
        for needle in [
            "反查成语典",
            "7 成语典故/00 反查/反查成语典.mdx",
            "00 反查/反查成语典.mdx",
        ] {
            let got = resolve_inputs(
                vec![needle.to_string()],
                std::slice::from_ref(&dir),
                &mut Finder::new(),
            );
            assert_eq!(got, vec![target.to_string_lossy()], "needle {needle}");
        }
        // A middle-segment directory resolves to the directory, which then
        // loads every dictionary below it.
        let got = resolve_inputs(
            vec!["00 反查".to_string()],
            std::slice::from_ref(&dir),
            &mut Finder::new(),
        );
        assert_eq!(got, vec![nested.to_string_lossy()], "directory needle");

        // Backslashes are accepted in every path form.
        let got = resolve_inputs(
            vec![r"7 成语典故\00 反查\反查成语典".to_string()],
            std::slice::from_ref(&dir),
            &mut Finder::new(),
        );
        assert_eq!(got, vec![target.to_string_lossy()]);
        let _ = fs::remove_dir_all(&dir);
    }

    /// `dict_base` writes the route and `dict_from_referer` reads it back; a
    /// change to one without the other would silently break root-absolute
    /// resources, so the pair is pinned together.
    #[test]
    fn dict_route_round_trips() {
        for base in ["", "/divi", "/deep/nested"] {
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
        // Missing next to the group file: kept raw for the `dicts:` search.
        assert_eq!(got[1], "b.mdx");
        assert_eq!(got[2], "sub/c.mdx");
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
    fn duplicate_headword_survives_colour_codes() {
        let body = "\x1b[1;38;2;67;172;67m上善若水\x1b[0m\n【拼音】：shàng shàn ruò shuǐ";
        assert_eq!(
            drop_duplicate_headword(body, "上善若水"),
            "【拼音】：shàng shàn ruò shuǐ"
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
