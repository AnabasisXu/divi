//! One JSONL event log for chats, tool calls and provider rounds.
//!
//! `request` events carry an id that every later event repeats, so a file that
//! mixes concurrent chats, CLI runs and test processes can still be grouped
//! back into individual questions. One writer, one path.

use serde_json::{json, Value};
use std::cell::RefCell;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

thread_local! {
    static REQUEST: RefCell<String> = const { RefCell::new(String::new()) };
}

static SEQ: AtomicU64 = AtomicU64::new(0);

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Start a request on this thread and return its id. Every later `event` on the
/// same thread repeats the id until the thread begins another request. Each chat
/// runs on its own blocking thread, so the id also separates concurrent chats.
pub(crate) fn begin_request() -> String {
    let id = format!(
        "{}-{}-{}",
        std::process::id(),
        now_ms(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    );
    REQUEST.with(|slot| *slot.borrow_mut() = id.clone());
    id
}

fn request_id() -> String {
    REQUEST.with(|slot| slot.borrow().clone())
}

/// Append one event. Fields are merged into a fixed envelope. A write failure
/// never affects the call being logged.
pub(crate) fn event(kind: &str, fields: Value) {
    let mut object = match fields {
        Value::Object(map) => map,
        _ => serde_json::Map::new(),
    };
    object.insert("ts".to_string(), json!(now_ms()));
    object.insert("pid".to_string(), json!(std::process::id()));
    let req = request_id();
    if !req.is_empty() {
        object.insert("req".to_string(), json!(req));
    }
    object.insert("ev".to_string(), json!(kind));
    append_line(&Value::Object(object).to_string());
}

/// Where events are being written, for the startup banner.
pub(crate) fn path_display() -> Option<String> {
    log_path().map(|path| path.display().to_string())
}

fn log_path() -> Option<PathBuf> {
    // Unit tests exercise the provider client; never let them append to the
    // log a running server is writing.
    if cfg!(test) {
        return None;
    }
    if let Ok(path) = std::env::var("PREV_AI_LOG") {
        let path = path.trim();
        if !path.is_empty() {
            return Some(PathBuf::from(path));
        }
    }
    let base = std::env::var("APPDATA")
        .map(PathBuf::from)
        .ok()
        .or_else(|| std::env::var("XDG_STATE_HOME").map(PathBuf::from).ok())
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .map(|home| PathBuf::from(home).join(".local").join("state"))
        })?;
    Some(base.join("prev").join("prev.log"))
}

fn append_line(line: &str) {
    let Some(path) = log_path() else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{line}");
    }
}
