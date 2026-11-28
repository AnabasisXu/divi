//! OpenAI-compatible provider client: one non-streaming tool round and one
//! streaming answer round.
//!
//! The chat loop lives in `main.rs`; this module only knows how to talk HTTP:
//! build the request body, read the reply, classify failures. That keeps it
//! testable against a raw TCP stub and free of actix and dictionary types.

use serde_json::{json, Value};
use std::io::{self, BufRead, BufReader};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

/// Answer budget for both rounds. The final answer is prose, not a word list.
const MAX_ANSWER_TOKENS: u64 = 900;
const TIMEOUT: Duration = Duration::from_secs(15);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Provider endpoint, read from the environment once per request.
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
    /// `PREV_AI_URL` and `PREV_AI_MODEL` are both required; `PREV_AI_KEY` and
    /// `PREV_AI_REASONING` are optional. Any required value missing or blank
    /// keeps the feature off.
    pub fn from_env() -> Option<AiConfig> {
        let url = std::env::var("PREV_AI_URL").ok()?.trim().to_string();
        let model = std::env::var("PREV_AI_MODEL").ok()?.trim().to_string();
        if url.is_empty() || model.is_empty() {
            return None;
        }
        let key = std::env::var("PREV_AI_KEY")
            .ok()
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty());
        let reasoning = std::env::var("PREV_AI_REASONING")
            .ok()
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty());
        Some(AiConfig {
            url,
            model,
            key,
            reasoning,
        })
    }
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

/// One non-streaming call. Returns the assistant text and any tool calls.
pub(crate) fn chat(cfg: &AiConfig, messages: &[Value], tools: &Value) -> Result<Reply, AiError> {
    chat_with_timeout(cfg, messages, tools, TIMEOUT)
}

fn chat_with_timeout(
    cfg: &AiConfig,
    messages: &[Value],
    tools: &Value,
    timeout: Duration,
) -> Result<Reply, AiError> {
    let body = request_body(cfg, messages, tools, "required", false);
    let raw = post(cfg, &body, "application/json", timeout)?
        .read_to_string()
        .map_err(classify)?;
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
    chat_stream_with_timeout(cfg, messages, tools, TIMEOUT, on_delta)
}

fn chat_stream_with_timeout(
    cfg: &AiConfig,
    messages: &[Value],
    tools: &Value,
    timeout: Duration,
    on_delta: &mut dyn FnMut(&str),
) -> Result<(), AiError> {
    let body = request_body(cfg, messages, tools, "none", true);
    let response = post(cfg, &body, "text/event-stream", timeout)?;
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
        if delta.contains("｜｜DSML｜｜") {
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
    Ok(())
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
        let got = chat_with_timeout(&cfg(&url), &[], &json!([]), TIMEOUT).unwrap();
        server.join().unwrap();
        assert_eq!(got.content, "");
        assert_eq!(got.tool_calls.len(), 2);
        assert_eq!(got.tool_calls[0].name, "search_words");
        assert_eq!(got.tool_calls[0].args["query"], "Dutch oven");
        assert_eq!(got.tool_calls[1].args, Value::Null);
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[test]
    fn request_carries_tools_choice_and_reasoning() {
        let reply = json!({"choices": [{"message": {"content": "hi"}}]});
        let (url, seen, server) = capture_stub(vec![reply.to_string().into_bytes()]);
        let mut config = cfg(&url);
        config.reasoning = Some("none".to_string());
        let tools = json!([{"type": "function", "function": {"name": "list_dictionaries"}}]);
        let messages = vec![json!({"role": "user", "content": "hi"})];
        chat_with_timeout(&config, &messages, &tools, TIMEOUT).unwrap();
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
        let error = chat_with_timeout(&cfg(&url), &[], &json!([]), TIMEOUT).unwrap_err();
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
        let error = chat_with_timeout(&cfg(&url), &[], &json!([]), Duration::from_millis(200))
            .unwrap_err();
        assert!(matches!(error, AiError::Timeout), "{error:?}");
        assert!(started.elapsed() < Duration::from_secs(2));
        server.join().unwrap();
    }

    #[test]
    fn rejects_empty_reply() {
        let reply = json!({"choices": [{"message": {"content": ""}}]});
        let (url, _seen, server) = capture_stub(vec![reply.to_string().into_bytes()]);
        let error = chat_with_timeout(&cfg(&url), &[], &json!([]), TIMEOUT).unwrap_err();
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
