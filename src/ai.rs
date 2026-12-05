//! OpenAI-compatible provider client: one non-streaming tool round and one
//! streaming answer round.
//!
//! The chat loop lives in `main.rs`; this module only knows how to talk HTTP:
//! build the request body, read the reply, classify failures. That keeps it
//! testable against a raw TCP stub and free of actix and dictionary types.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, BufReader};
use std::path::Path;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

/// Answer budget for both rounds. The final answer is prose, not a word list.
const MAX_ANSWER_TOKENS: u64 = 900;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Default ceiling for one provider round. Free gateways show a long tail: a
/// 6-call sample had 1.0 s to 18.7 s, so 15 s cut real answers.
const DEFAULT_TIMEOUT_SECS: u64 = 120;
const MIN_TIMEOUT_SECS: u64 = 5;
const MAX_TIMEOUT_SECS: u64 = 600;

/// One provider round, from `PREV_AI_TIMEOUT` (seconds) with a 60 s default.
fn request_timeout() -> Duration {
    timeout_from(std::env::var("PREV_AI_TIMEOUT").ok().as_deref())
}

fn timeout_from(raw: Option<&str>) -> Duration {
    let secs = raw
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_TIMEOUT_SECS)
        .clamp(MIN_TIMEOUT_SECS, MAX_TIMEOUT_SECS);
    Duration::from_secs(secs)
}

/// The handler waits this long for the chat task's first message. Two attempts
/// plus slack, so the task's own timeout decides, not this wrapper.
pub(crate) fn first_msg_wait() -> Duration {
    request_timeout() * 2 + Duration::from_secs(10)
}

/// Only a transport failure is worth one retry. A timeout already burned the
/// full budget, and retrying it doubles a stall the user is watching; a status
/// code or a malformed reply will not change on a second try.
fn retryable(error: &AiError) -> bool {
    matches!(error, AiError::Transport(_))
}

/// Provider endpoint, read from an env-style file and the environment.
#[derive(Clone)]
pub(crate) struct AiConfig {
    /// Complete `chat/completions` URL.
    pub url: String,
    pub model: String,
    pub key: Option<String>,
    /// `reasoning_effort` sent when set. Reasoning models otherwise spend the
    /// whole token budget thinking and return no answer.
    pub reasoning: Option<String>,
}

/// One tool call requested by the model. `args` is the parsed `arguments`
/// string; a value that is not valid JSON becomes `Null`, and the tool layer
/// reports the missing argument back to the model.
#[derive(Clone, Debug)]
pub(crate) struct ToolCall {
    pub id: String,
    pub name: String,
    pub args: Value,
}

/// `choices[0].message` of a non-streaming reply.
#[derive(Debug, Default)]
pub(crate) struct Reply {
    pub content: String,
    pub tool_calls: Vec<ToolCall>,
}

#[derive(Debug)]
pub(crate) enum AiError {
    NotConfigured,
    Timeout,
    Status(u16),
    Transport(String),
    Parse(String),
}

impl AiError {
    /// Text for the SSE `error` event: a classification, never model output.
    pub(crate) fn message(&self) -> String {
        match self {
            AiError::NotConfigured => "ai provider not configured".to_string(),
            AiError::Timeout => "provider timeout".to_string(),
            AiError::Status(code) => format!("provider returned status {code}"),
            AiError::Transport(detail) => format!("provider unreachable: {detail}"),
            AiError::Parse(msg) => format!("provider reply not understood: {msg}"),
        }
    }

    /// True when nothing came back from the provider at all, so the caller can
    /// still answer with a status code instead of opening a stream.
    pub(crate) fn unreachable(&self) -> bool {
        matches!(self, AiError::Transport(_))
    }
}

impl AiConfig {
    /// Load an env-style file, then let real environment variables override
    /// it. `PREV_AI_URL` and `PREV_AI_MODEL` are required; key and reasoning
    /// are optional. Any required value missing or blank turns the feature off.
    pub fn load(path: Option<&Path>) -> Result<Option<AiConfig>, String> {
        let mut values: HashMap<String, String> = HashMap::new();
        let mut key_reference: Option<String> = None;
        if let Some(path) = path {
            let text = fs::read_to_string(path)
                .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
            // Read the raw text first: it names the variable, which the error
            // message needs when the expansion comes up empty.
            for (key, raw) in parse_env_raw(&text) {
                if key == "PREV_AI_KEY" {
                    let raw = raw.trim().to_string();
                    if let Some(name) = raw
                        .strip_prefix("${")
                        .and_then(|rest| rest.strip_suffix('}'))
                    {
                        key_reference = Some(name.to_string());
                    }
                }
            }
            for (key, value) in parse_env(&text) {
                values.insert(key, value);
            }
        }
        for key in [
            "PREV_AI_URL",
            "PREV_AI_MODEL",
            "PREV_AI_KEY",
            "PREV_AI_REASONING",
        ] {
            if let Ok(value) = std::env::var(key) {
                values.insert(key.to_string(), value);
            }
        }
        let url = values
            .get("PREV_AI_URL")
            .map(|v| v.trim().to_string())
            .unwrap_or_default();
        let model = values
            .get("PREV_AI_MODEL")
            .map(|v| v.trim().to_string())
            .unwrap_or_default();
        if url.is_empty() || model.is_empty() {
            return Ok(None);
        }
        // A config that names a variable which resolves to nothing is a setup
        // error: without this check the provider answers 401 and the reason is
        // invisible.
        if let Some(name) = key_reference.as_deref() {
            if values.get("PREV_AI_KEY").map(|v| v.trim().is_empty()).unwrap_or(true) {
                return Err(format!(
                    "PREV_AI_KEY=${{{name}}} resolved to empty; export {name} or add it to {}",
                    secrets_files()
                        .first()
                        .map(|path| path.display().to_string())
                        .unwrap_or_else(|| "the secrets file".to_string())
                ));
            }
        }
        let key = values
            .get("PREV_AI_KEY")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        let reasoning = values
            .get("PREV_AI_REASONING")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        Ok(Some(AiConfig {
            url,
            model,
            key,
            reasoning,
        }))
    }
}

/// `KEY=VALUE` lines. Blank lines and full-line `#` / `;` comments are
/// ignored; an optional `export ` prefix and one pair of matching quotes are
/// stripped; `${NAME}` is replaced from the environment or the secrets file
/// (a missing name becomes empty, so an unset key stays unconfigured).
pub(crate) fn parse_env(text: &str) -> Vec<(String, String)> {
    parse_env_raw(text)
        .into_iter()
        .map(|(key, value)| (key, expand_with(&value, secret_lookup)))
        .collect()
}

/// Where `KEY=${NAME}` gets `NAME` from: the process, then the user's secrets
/// file. The CLI is often started from a shell that never sourced it, and a
/// blank key then shows up as a provider 401 instead of a clear error.
fn secret_lookup(name: &str) -> Option<String> {
    if let Ok(value) = std::env::var(name) {
        if !value.trim().is_empty() {
            return Some(value);
        }
    }
    for path in secrets_files() {
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        for (key, value) in parse_env_raw(&text) {
            if key == name && !value.trim().is_empty() {
                return Some(value);
            }
        }
    }
    None
}

/// `PREV_SECRETS` may name one file; otherwise the usual sources are tried in
/// order. A missing file is not an error, it just contributes nothing.
fn secrets_files() -> Vec<std::path::PathBuf> {
    if let Ok(path) = std::env::var("PREV_SECRETS") {
        let path = path.trim();
        if !path.is_empty() {
            return vec![std::path::PathBuf::from(path)];
        }
    }
    // HOME on POSIX, USERPROFILE on Windows; APPDATA is the last resort.
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(std::path::PathBuf::from)
        .unwrap_or_default();
    let mut files = vec![
        home.join(".secrets").join("env"),
        home.join(".config").join("prev").join("secrets.env"),
    ];
    if let Some(appdata) = std::env::var_os("APPDATA") {
        files.push(std::path::PathBuf::from(appdata).join("prev").join("secrets.env"));
    }
    files
}

/// The same file parse without expanding `${NAME}`. Dictionary search paths and
/// group lists use this so a name with `$` or a later expansion is not eaten.
pub(crate) fn parse_env_raw(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line).trim();
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() || !key.chars().all(|c| c.is_ascii_uppercase() || c == '_') {
            continue;
        }
        let mut value = value.trim().to_string();
        if value.len() >= 2 {
            let first = value.as_bytes()[0] as char;
            let last = value.as_bytes()[value.len() - 1] as char;
            if (first == '"' && last == '"') || (first == '\'' && last == '\'') {
                value = value[1..value.len() - 1].to_string();
            }
        }
        out.push((key.to_string(), value));
    }
    out
}


fn expand_with<F: Fn(&str) -> Option<String>>(value: &str, lookup: F) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(at) = rest.find("${") {
        out.push_str(&rest[..at]);
        let after = &rest[at + 2..];
        let Some(end) = after.find('}') else {
            out.push_str(&rest[at..]);
            return out;
        };
        let name = &after[..end];
        if let Some(found) = lookup(name) {
            out.push_str(&found);
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

/// Request body shared by both rounds. Tools are always offered; the second
/// round forbids calls with `tool_choice: "none"` so the loop stays at two
/// provider calls.
fn request_body(
    cfg: &AiConfig,
    messages: &[Value],
    tools: &Value,
    tool_choice: &str,
    stream: bool,
) -> String {
    let mut request = json!({
        "model": cfg.model,
        "stream": stream,
        "max_tokens": MAX_ANSWER_TOKENS,
        "messages": messages,
        "tools": tools,
        "tool_choice": tool_choice,
    });
    if let Some(reasoning) = cfg.reasoning.as_deref() {
        request["reasoning_effort"] = json!(reasoning);
    }
    request.to_string()
}

/// Agents are cached per timeout so production calls reuse one connection pool
/// (keep-alive) while tests can dial the timeout down without a second client.
fn agent(timeout: Duration) -> ureq::Agent {
    static AGENTS: LazyLock<Mutex<Vec<(Duration, ureq::Agent)>>> =
        LazyLock::new(|| Mutex::new(Vec::new()));
    let mut agents = AGENTS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, agent)) = agents.iter().find(|(t, _)| *t == timeout) {
        return agent.clone();
    }
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .timeout_recv_body(Some(timeout))
        .timeout_connect(Some(CONNECT_TIMEOUT.min(timeout)))
        .build()
        .into();
    agents.push((timeout, agent.clone()));
    agent
}

fn post(cfg: &AiConfig, body: &str, accept: &str, timeout: Duration) -> Result<ureq::Body, AiError> {
    let mut builder = agent(timeout)
        .post(&cfg.url)
        .header("Content-Type", "application/json")
        .header("Accept", accept);
    if let Some(key) = cfg.key.as_deref() {
        builder = builder.header("Authorization", &format!("Bearer {key}"));
    }
    let response = builder.send(body).map_err(classify)?;
    Ok(response.into_body())
}

/// One non-streaming round with an explicit `tool_choice`: "required" for the
/// first round, "auto" when the model may retry a search with other words.
pub(crate) fn chat_mode(
    cfg: &AiConfig,
    messages: &[Value],
    tools: &Value,
    tool_choice: &str,
) -> Result<Reply, AiError> {
    chat_with_timeout(cfg, messages, tools, tool_choice, request_timeout())
}

fn chat_with_timeout(
    cfg: &AiConfig,
    messages: &[Value],
    tools: &Value,
    tool_choice: &str,
    timeout: Duration,
) -> Result<Reply, AiError> {
    let body = request_body(cfg, messages, tools, tool_choice, false);
    let mut attempt = 0;
    let raw = loop {
        let started = Instant::now();
        match post(cfg, &body, "application/json", timeout)
            .and_then(|mut body| body.read_to_string().map_err(classify))
        {
            Ok(raw) => {
                log_provider("chat", started.elapsed(), cfg, Ok(0));
                break raw;
            }
            Err(error) if attempt == 0 && retryable(&error) => {
                log_provider("chat-retry", started.elapsed(), cfg, Err(&error));
                attempt += 1;
            }
            Err(error) => {
                log_provider("chat", started.elapsed(), cfg, Err(&error));
                return Err(error);
            }
        }
    };
    let value: Value = serde_json::from_str(&raw)
        .map_err(|e| AiError::Parse(format!("reply is not JSON: {e}")))?;
    let message = value
        .pointer("/choices/0/message")
        .ok_or_else(|| AiError::Parse("reply has no choices[0].message".to_string()))?;
    let content = message
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let mut tool_calls = Vec::new();
    if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
        for (at, call) in calls.iter().enumerate() {
            let name = call
                .pointer("/function/name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if name.is_empty() {
                continue;
            }
            let id = call
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(String::from)
                .unwrap_or_else(|| format!("call_{at}"));
            let args = match call.pointer("/function/arguments") {
                Some(Value::String(text)) => {
                    serde_json::from_str(text).unwrap_or(Value::Null)
                }
                Some(value) => value.clone(),
                None => Value::Null,
            };
            tool_calls.push(ToolCall {
                id,
                name: name.to_string(),
                args,
            });
        }
    }
    // A model that ignores tool_choice can serialize the call as DSML text.
    // Both bar widths have been seen; never forward that as an answer.
    if content.contains("DSML") {
        return Err(AiError::Parse(
            "provider emitted tool markup in the answer".to_string(),
        ));
    }
    if content.is_empty() && tool_calls.is_empty() {
        return Err(AiError::Parse("reply has neither text nor tool calls".to_string()));
    }
    Ok(Reply {
        content,
        tool_calls,
    })
}

/// One streaming call. `on_delta` fires as each content chunk arrives, so the
/// caller can write it out before the rest of the answer exists.
pub(crate) fn chat_stream(
    cfg: &AiConfig,
    messages: &[Value],
    tools: &Value,
    on_delta: &mut dyn FnMut(&str),
) -> Result<(), AiError> {
    chat_stream_with_timeout(cfg, messages, tools, request_timeout(), on_delta)
}

fn chat_stream_with_timeout(
    cfg: &AiConfig,
    messages: &[Value],
    tools: &Value,
    timeout: Duration,
    on_delta: &mut dyn FnMut(&str),
) -> Result<(), AiError> {
    let body = request_body(cfg, messages, tools, "none", true);
    let mut attempt = 0;
    loop {
        let started = Instant::now();
        let mut emitted = 0usize;
        let mut counting = |text: &str| {
            emitted += 1;
            on_delta(text);
        };
        match stream_once(cfg, &body, timeout, &mut counting) {
            Ok(count) => {
                log_provider("stream", started.elapsed(), cfg, Ok(count));
                return Ok(());
            }
            // A retry is only safe before any text reached the reader.
            Err(error) if attempt == 0 && emitted == 0 && retryable(&error) => {
                log_provider("stream-retry", started.elapsed(), cfg, Err(&error));
                attempt += 1;
            }
            Err(error) => {
                log_provider("stream", started.elapsed(), cfg, Err(&error));
                return Err(error);
            }
        }
    }
}

fn stream_once(
    cfg: &AiConfig,
    body: &str,
    timeout: Duration,
    on_delta: &mut dyn FnMut(&str),
) -> Result<usize, AiError> {
    let response = post(cfg, body, "text/event-stream", timeout)?;
    let mut reader = BufReader::new(response.into_reader());
    let mut line = Vec::new();
    let mut count = 0usize;

    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) => return Err(classify_io(e)),
        }
        // `read_until` always stops on a newline, so a multi-byte character is
        // never split here. Bytes that are not UTF-8 are dropped whole rather
        // than rewritten into replacement characters.
        let Ok(event) = std::str::from_utf8(&line) else {
            continue;
        };
        let Some(payload) = event.trim_end().strip_prefix("data:") else {
            continue;
        };
        let payload = payload.trim_start();
        if payload.trim() == "[DONE]" {
            break;
        }
        let Ok(event) = serde_json::from_str::<Value>(payload) else {
            continue;
        };
        let Some(delta) = event
            .pointer("/choices/0/delta/content")
            .and_then(Value::as_str)
        else {
            continue;
        };
        if delta.is_empty() {
            continue;
        }
        // A model that ignores tool_choice can serialize a call as DSML text.
        // That is not an answer; surface it as an error instead of rendering it.
        if delta.to_lowercase().contains("dsml") {
            return Err(AiError::Parse(
                "provider emitted tool markup in the answer".to_string(),
            ));
        }
        on_delta(delta);
        count += 1;
    }

    if count == 0 {
        return Err(AiError::Parse("provider stream had no content".to_string()));
    }
    Ok(count)
}

/// Append one `provider` event per attempt. A failure here never affects the
/// chat. The request id comes from the thread-local context `log` keeps, so a
/// provider line joins the chat that issued it even when the file interleaves.
fn log_provider(phase: &str, elapsed: Duration, cfg: &AiConfig, outcome: Result<usize, &AiError>) {
    let mut fields = json!({
        "phase": phase,
        "ms": elapsed.as_millis() as u64,
        "model": cfg.model.clone(),
        "ok": outcome.is_ok(),
    });
    match outcome {
        Ok(count) if count > 0 => fields["deltas"] = json!(count),
        Ok(_) => {}
        Err(AiError::Timeout) => fields["error"] = json!("timeout"),
        Err(AiError::Status(code)) => {
            fields["error"] = json!("status");
            fields["http_status"] = json!(code);
        }
        Err(AiError::Transport(detail)) => {
            fields["error"] = json!("transport");
            fields["detail"] = json!(detail);
        }
        Err(AiError::Parse(detail)) => {
            fields["error"] = json!("parse");
            fields["detail"] = json!(detail);
        }
        Err(AiError::NotConfigured) => fields["error"] = json!("not-configured"),
    }
    crate::log::event("provider", fields);
}

fn classify(err: ureq::Error) -> AiError {
    match err {
        ureq::Error::StatusCode(code) => AiError::Status(code),
        ureq::Error::Timeout(_) => AiError::Timeout,
        other => AiError::Transport(other.to_string()),
    }
}

fn classify_io(err: io::Error) -> AiError {
    if matches!(
        err.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
    ) {
        return AiError::Timeout;
    }
    let text = err.to_string().to_ascii_lowercase();
    if text.contains("timed out") || text.contains("timeout") {
        return AiError::Timeout;
    }
    AiError::Transport(err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    /// Short budget for the stub server so a hung test fails fast.
    const TIMEOUT: Duration = Duration::from_secs(2);
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::{Arc, Mutex as StdMutex};
    use std::thread::{self, JoinHandle};
    use std::time::Instant;

    /// Raw HTTP stub: one connection, then `frames` written `gap` apart. An
    /// empty frame list means the body never arrives, which is the timeout case.
    fn stub(status: &str, frames: Vec<Vec<u8>>, gap: Duration) -> (String, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let status = status.to_string();
        let handle = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            read_request(&mut sock);
            write!(
                sock,
                "HTTP/1.1 {status}\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            for frame in frames {
                thread::sleep(gap);
                if sock.write_all(&frame).is_err() {
                    return;
                }
                let _ = sock.flush();
            }
        });
        (format!("http://{addr}/v1/chat/completions"), handle)
    }

    /// Stub that records request bodies so tests can assert on what was sent.
    fn capture_stub(
        replies: Vec<Vec<u8>>,
    ) -> (String, Arc<StdMutex<Vec<String>>>, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let log = seen.clone();
        let handle = thread::spawn(move || {
            for reply in replies {
                let (mut sock, _) = listener.accept().unwrap();
                let body = read_request(&mut sock);
                log.lock().unwrap().push(body);
                write!(
                    sock,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n"
                )
                .unwrap();
                let _ = sock.write_all(&reply);
                let _ = sock.flush();
            }
        });
        (format!("http://{addr}/v1/chat/completions"), seen, handle)
    }

    /// Consume headers and the request body before answering. Closing a socket
    /// that still holds unread request bytes sends a reset instead of a FIN,
    /// which can truncate the reply the test just wrote.
    fn read_request(sock: &mut TcpStream) -> String {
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

    /// One SSE frame carrying `content` as the model delta.
    fn sse(content: &str) -> Vec<u8> {
        let event = json!({"choices": [{"delta": {"content": content}}]});
        format!("data: {event}\n\n").into_bytes()
    }

    fn cfg(url: &str) -> AiConfig {
        AiConfig {
            url: url.to_string(),
            model: "stub".to_string(),
            key: None,
            reasoning: None,
        }
    }

    #[test]
    fn timeout_env_is_clamped() {
        assert_eq!(timeout_from(None), Duration::from_secs(DEFAULT_TIMEOUT_SECS));
        assert_eq!(timeout_from(Some("120")), Duration::from_secs(120));
        assert_eq!(timeout_from(Some(" 8 ")), Duration::from_secs(8));
        assert_eq!(timeout_from(Some("1")), Duration::from_secs(MIN_TIMEOUT_SECS));
        assert_eq!(timeout_from(Some("9999")), Duration::from_secs(MAX_TIMEOUT_SECS));
        assert_eq!(timeout_from(Some("soon")), Duration::from_secs(DEFAULT_TIMEOUT_SECS));
    }

    #[test]
    fn only_transport_failures_are_retried() {
        assert!(!retryable(&AiError::Timeout));
        assert!(retryable(&AiError::Transport("reset".to_string())));
        assert!(!retryable(&AiError::Status(429)));
        assert!(!retryable(&AiError::Parse("bad json".to_string())));
    }

    #[test]
    fn parses_tool_calls_and_text() {
        let reply = json!({"choices": [{"message": {
            "content": "",
            "tool_calls": [
                {"id": "call_1", "type": "function", "function": {
                    "name": "search_words", "arguments": "{\"query\":\"Dutch oven\"}"}},
                {"id": "call_2", "type": "function", "function": {
                    "name": "list_dictionaries", "arguments": "not json"}},
            ],
        }}]});
        let (url, seen, server) = capture_stub(vec![reply.to_string().into_bytes()]);
        let got = chat_with_timeout(&cfg(&url), &[], &json!([]), "required", TIMEOUT).unwrap();
        server.join().unwrap();
        assert_eq!(got.content, "");
        assert_eq!(got.tool_calls.len(), 2);
        assert_eq!(got.tool_calls[0].name, "search_words");
        assert_eq!(got.tool_calls[0].args["query"], "Dutch oven");
        assert_eq!(got.tool_calls[1].args, Value::Null);
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[test]
    fn env_file_parses_quotes_and_comments() {
        let got = parse_env(
            "# comment\n\
             ; other comment\n\
             PREV_AI_URL = \"https://example.test/v1\"\n\
             export PREV_AI_MODEL='m'\n\
             not a pair\n\
             lower_key = nope\n",
        );
        assert_eq!(
            got,
            vec![
                ("PREV_AI_URL".to_string(), "https://example.test/v1".to_string()),
                ("PREV_AI_MODEL".to_string(), "m".to_string())
            ]
        );
    }

    #[test]
    fn env_file_expands_variables() {
        assert_eq!(
            expand_with("a${X}b", |name| (name == "X").then(|| "Y".to_string())),
            "aYb"
        );
        assert_eq!(expand_with("${MISSING}", |_| None), "");
        assert_eq!(expand_with("keep ${unclosed", |_| None), "keep ${unclosed");
    }

    #[test]
    fn env_file_expands_only_at_the_start() {
        let got = parse_env_raw("PREV_DICTS=$1;$2\nPREV_AI_KEY=${MISSING}\n");
        assert_eq!(got[0].1, "$1;$2");
        assert_eq!(got[1].1, "${MISSING}");
    }

    /// A shell that never sourced the secrets file must still get the key: the
    /// name is resolved from the file, not only from the process.
    #[test]
    fn a_key_reference_resolves_from_the_secrets_file() {
        let dir = std::env::temp_dir().join(format!("prev-secrets-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("env");
        fs::write(&file, "PREV_TEST_KEY=secret-value\n").unwrap();
        std::env::set_var("PREV_SECRETS", &file);
        std::env::remove_var("PREV_TEST_KEY");

        let got = parse_env("PREV_AI_KEY=${PREV_TEST_KEY}\n");
        assert_eq!(got[0].1, "secret-value");

        std::env::remove_var("PREV_SECRETS");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn request_carries_tools_choice_and_reasoning() {
        let reply = json!({"choices": [{"message": {"content": "hi"}}]});
        let (url, seen, server) = capture_stub(vec![reply.to_string().into_bytes()]);
        let mut config = cfg(&url);
        config.reasoning = Some("none".to_string());
        let tools = json!([{"type": "function", "function": {"name": "list_dictionaries"}}]);
        let messages = vec![json!({"role": "user", "content": "hi"})];
        chat_with_timeout(&config, &messages, &tools, "required", TIMEOUT).unwrap();
        server.join().unwrap();
        let body: Value = serde_json::from_str(&seen.lock().unwrap()[0]).unwrap();
        assert_eq!(body["stream"], false);
        assert_eq!(body["tool_choice"], "required");
        assert_eq!(body["reasoning_effort"], "none");
        assert_eq!(body["tools"][0]["function"]["name"], "list_dictionaries");
        assert_eq!(body["messages"][0]["content"], "hi");
    }

    #[test]
    fn streaming_round_forbids_tool_calls() {
        let (url, seen, server) = capture_stub(vec![sse("你好")]);
        let mut deltas = Vec::new();
        let mut config = cfg(&url);
        config.key = Some("k".to_string());
        chat_stream_with_timeout(
            &config,
            &[json!({"role": "user", "content": "hi"})],
            &json!([]),
            TIMEOUT,
            &mut |text| deltas.push(text.to_string()),
        )
        .unwrap();
        let body: Value = serde_json::from_str(&seen.lock().unwrap()[0]).unwrap();
        server.join().unwrap();
        assert_eq!(deltas, vec!["你好".to_string()]);
        assert_eq!(body["stream"], true);
        assert_eq!(body["tool_choice"], "none");
        assert_eq!(body["tools"], json!([]));
    }

    #[test]
    fn splits_deltas_across_chunks() {
        let (url, server) = stub(
            "200 OK",
            vec![sse("Dutch "), sse("oven")],
            Duration::from_millis(10),
        );
        let mut got = String::new();
        chat_stream_with_timeout(&cfg(&url), &[], &json!([]), TIMEOUT, &mut |text| {
            got.push_str(text)
        })
        .unwrap();
        server.join().unwrap();
        assert_eq!(got, "Dutch oven");
    }

    #[test]
    fn skips_invalid_utf8_frame() {
        let mut bad = b"data: {\"choices\":[{\"delta\":{\"content\":\"".to_vec();
        bad.extend_from_slice(&[0xff, 0xfe]);
        bad.extend_from_slice(b"\"}}]}\n\n");
        let (url, server) = stub("200 OK", vec![bad, sse("ok")], Duration::from_millis(10));
        let mut got = String::new();
        chat_stream_with_timeout(&cfg(&url), &[], &json!([]), TIMEOUT, &mut |text| {
            got.push_str(text)
        })
        .unwrap();
        server.join().unwrap();
        assert_eq!(got, "ok");
        assert!(!got.contains('\u{fffd}'));
    }

    #[test]
    fn classifies_provider_status() {
        let (url, server) = stub("500 Internal Server Error", vec![], Duration::ZERO);
        let error = chat_with_timeout(&cfg(&url), &[], &json!([]), "required", TIMEOUT).unwrap_err();
        server.join().unwrap();
        assert!(matches!(error, AiError::Status(500)), "{error:?}");
    }

    #[test]
    fn classifies_silent_provider_as_timeout() {
        // Headers, then silence with the socket left open: only the client's
        // own timeout can end this read.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            read_request(&mut sock);
            write!(
                sock,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            thread::sleep(Duration::from_secs(2));
        });
        let url = format!("http://{addr}/v1/chat/completions");
        let started = Instant::now();
        let error = chat_with_timeout(&cfg(&url), &[], &json!([]), "required", Duration::from_millis(200))
            .unwrap_err();
        assert!(matches!(error, AiError::Timeout), "{error:?}");
        assert!(started.elapsed() < Duration::from_secs(2));
        server.join().unwrap();
    }

    #[test]
    fn rejects_empty_reply() {
        let reply = json!({"choices": [{"message": {"content": ""}}]});
        let (url, _seen, server) = capture_stub(vec![reply.to_string().into_bytes()]);
        let error = chat_with_timeout(&cfg(&url), &[], &json!([]), "required", TIMEOUT).unwrap_err();
        server.join().unwrap();
        assert!(matches!(error, AiError::Parse(_)), "{error:?}");
    }

    #[test]
    fn empty_stream_is_an_error() {
        let (url, server) = stub(
            "200 OK",
            vec![b"data: {\"choices\":[{\"delta\":{}}]}\n\n".to_vec()],
            Duration::ZERO,
        );
        let error =
            chat_stream_with_timeout(&cfg(&url), &[], &json!([]), TIMEOUT, &mut |_| {}).unwrap_err();
        server.join().unwrap();
        assert!(matches!(error, AiError::Parse(_)), "{error:?}");
    }
}
