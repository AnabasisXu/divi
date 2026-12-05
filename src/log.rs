//! One JSONL event log for chats, tool calls and provider rounds.
//!
//! `request` events carry an id that every later event repeats, so a file that
//! mixes concurrent chats, CLI runs and test processes can still be grouped
//! back into individual questions. One writer, one path.

use serde_json::{json, Value};
use std::cell::RefCell;
use std::fs::{self, OpenOptions};
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

thread_local! {
    static REQUEST: RefCell<String> = const { RefCell::new(String::new()) };
}

static SEQ: AtomicU64 = AtomicU64::new(0);
/// `cli` or `web`, set once at startup. It only names the file; the format is
/// the same, so one reader works for both.
static ROLE: OnceLock<&'static str> = OnceLock::new();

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

/// Name the writer. The service and the command line often run as the same
/// user, and two processes appending to one file interleave their lines.
pub(crate) fn set_role(role: &'static str) {
    let _ = ROLE.set(role);
}

fn role() -> &'static str {
    ROLE.get().copied().unwrap_or("prev")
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
    // Next to the binary, so a checkout or install keeps its trace with it.
    // The role in the name keeps a service and a CLI run out of one file.
    let exe = std::env::current_exe().ok()?;
    Some(exe.parent()?.join(format!("{}.log", role())))
}

fn append_line(line: &str) {
    let Some(path) = log_path() else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    // The log holds whole questions and answers, so it must not be readable by
    // other local users. On Windows the per-user profile already limits it.
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    options.mode(0o600);
    if let Ok(mut file) = options.open(path) {
        #[cfg(unix)]
        let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
        let _ = writeln!(file, "{line}");
    }
}
