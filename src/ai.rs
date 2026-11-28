//! Reverse-dictionary client: one OpenAI-compatible streaming call.
//!
//! The provider is asked for one JSON object per line; this module turns that
//! text stream into [`Candidate`] callbacks so the HTTP layer can forward each
//! word the moment it arrives. It knows nothing about actix or the dictionary
//! index, so it can be tested against a raw TCP stub.

use serde_json::{json, Value};
use std::io::{self, BufRead, BufReader};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

/// Fixed by the contract: at most five candidates, one turn, fifteen seconds.
pub(crate) const MAX_CANDIDATES: usize = 5;
const TIMEOUT: Duration = Duration::from_secs(15);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_WORD_CHARS: usize = 64;
const MAX_GLOSS_CHARS: usize = 120;

const SYSTEM_PROMPT: &str = "你是反向词典。根据用户的中文描述，给出最多 5 个最贴切的英语单词或固定搭配，按匹配度排序。\n每行只输出一个 JSON 对象，字段是 word 和 gloss。不要输出数组、代码围栏或其它文字。";

/// Provider endpoint, read from the environment once per request.
pub(crate) struct AiConfig {
    /// Complete `chat/completions` URL.
    pub url: String,
    pub model: String,
    pub key: Option<String>,
    /// `reasoning_effort` sent when set. Reasoning models otherwise spend the
    /// whole token budget thinking and return no candidate.
    pub reasoning: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct Candidate {
    pub word: String,
    pub gloss: String,
}

#[derive(Debug, Default)]
pub(crate) struct AiStats {
    /// From request start until the first parsed candidate.
    pub ttft_ms: u64,
    /// From request start until the provider stream ended or was closed.
    pub provider_ms: u64,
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
    /// `PREV_AI_URL` and `PREV_AI_MODEL` are both required; `PREV_AI_KEY` is
    /// optional. Any of them missing or blank keeps the feature off.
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
        Some(AiConfig { url, model, key, reasoning })
    }
}

/// One blocking streaming call. `on_candidate` fires as each line parses, so the
/// caller can write it out before the rest of the reply exists.
pub(crate) fn stream(
    cfg: &AiConfig,
    description: &str,
    on_candidate: &mut dyn FnMut(Candidate),
) -> Result<AiStats, AiError> {
    stream_with_timeout(cfg, description, TIMEOUT, on_candidate)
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

fn stream_with_timeout(
    cfg: &AiConfig,
    description: &str,
    timeout: Duration,
    on_candidate: &mut dyn FnMut(Candidate),
) -> Result<AiStats, AiError> {
    let started = Instant::now();
    let mut request = json!({
        "model": cfg.model,
        "stream": true,
        "max_tokens": 220,
        "messages": [
            {"role": "system", "content": SYSTEM_PROMPT},
            {"role": "user", "content": description},
        ],
    });
    if let Some(reasoning) = cfg.reasoning.as_deref() {
        request["reasoning_effort"] = json!(reasoning);
    }
    let request = request.to_string();

    let mut builder = agent(timeout)
        .post(&cfg.url)
        .header("Content-Type", "application/json")
        .header("Accept", "text/event-stream");
    if let Some(key) = cfg.key.as_deref() {
        builder = builder.header("Authorization", &format!("Bearer {key}"));
    }
    let response = builder.send(request.as_str()).map_err(classify)?;
    let mut reader = BufReader::new(response.into_body().into_reader());

    // `raw` keeps the whole text for the array fallback; `pending` holds the
    // NDJSON line still waiting for its newline.
    let mut raw = String::new();
    let mut pending = String::new();
    let mut line = Vec::new();
    let mut count = 0usize;
    let mut ttft_ms = 0u64;

    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) => return Err(classify_io(e)),
        }
        // `read_until` always stops on a newline, so a multi-byte character is
        // never split here. Bytes that are not UTF-8 are dropped whole: decoding
        // them lossily would rewrite them into replacement characters and could
        // smuggle those into a candidate.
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
        raw.push_str(delta);
        pending.push_str(delta);
        while let Some(at) = pending.find('\n') {
            let row: String = pending.drain(..=at).collect();
            if let Some(candidate) = parse_candidate(&row) {
                if count == 0 {
                    ttft_ms = started.elapsed().as_millis() as u64;
                }
                on_candidate(candidate);
                count += 1;
                if count == MAX_CANDIDATES {
                    break;
                }
            }
        }
        if count == MAX_CANDIDATES {
            break;
        }
    }

    // A provider that never closes the last line still gets parsed.
    if count < MAX_CANDIDATES {
        if let Some(candidate) = parse_candidate(&pending) {
            if count == 0 {
                ttft_ms = started.elapsed().as_millis() as u64;
            }
            on_candidate(candidate);
            count += 1;
        }
    }

    // Only when not a single NDJSON line parsed: accept a fenced JSON array.
    if count == 0 {
        for candidate in array_candidates(&raw) {
            if count == 0 {
                ttft_ms = started.elapsed().as_millis() as u64;
            }
            on_candidate(candidate);
            count += 1;
            if count == MAX_CANDIDATES {
                break;
            }
        }
    }
    if count == 0 {
        return Err(AiError::Parse("no candidate lines".to_string()));
    }
    Ok(AiStats {
        ttft_ms,
        provider_ms: started.elapsed().as_millis() as u64,
    })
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

/// One NDJSON line: a JSON object with non-empty `word` and `gloss`. Fence
/// markers and anything that is not an object are ignored.
fn parse_candidate(line: &str) -> Option<Candidate> {
    let text = line
        .trim()
        .trim_start_matches("```json")
        .trim_start_matches("```")
        .trim();
    if !text.starts_with('{') {
        return None;
    }
    let value: Value = serde_json::from_str(text).ok()?;
    candidate_from(&value)
}

fn candidate_from(value: &Value) -> Option<Candidate> {
    let object = value.as_object()?;
    let word = object.get("word")?.as_str()?.trim();
    let gloss = object.get("gloss")?.as_str()?.trim();
    if word.is_empty() || gloss.is_empty() {
        return None;
    }
    Some(Candidate {
        word: truncate_chars(word, MAX_WORD_CHARS),
        gloss: truncate_chars(gloss, MAX_GLOSS_CHARS),
    })
}

/// Fallback shape: a whole reply that is a JSON array, with or without fences.
fn array_candidates(raw: &str) -> Vec<Candidate> {
    let text = raw.trim();
    let text = text
        .strip_prefix("```json")
        .or_else(|| text.strip_prefix("```"))
        .unwrap_or(text);
    let text = text.trim().strip_suffix("```").unwrap_or(text).trim();
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Array(items)) => items.iter().filter_map(candidate_from).collect(),
        _ => Vec::new(),
    }
}

fn truncate_chars(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((at, _)) => text[..at].to_string(),
        None => text.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::thread::{self, JoinHandle};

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

    /// Consume headers and the request body before answering. Closing a socket
    /// that still holds unread request bytes sends a reset instead of a FIN,
    /// which can truncate the reply the test just wrote.
    fn read_request(sock: &mut TcpStream) {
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
    fn splits_ndjson_across_chunks() {
        let (url, server) = stub(
            "200 OK",
            vec![
                sse(r#"{"word":"Dutch ov"#),
                sse(
                    "en\",\"gloss\":\"在被窝里放屁后把被子捂紧\"}\n{\"word\":\"sop up\",\"gloss\":\"擦干净\"}\n",
                ),
            ],
            Duration::from_millis(10),
        );
        let mut seen = Vec::new();
        let stats = stream_with_timeout(&cfg(&url), "desc", TIMEOUT, &mut |c| seen.push(c)).unwrap();
        server.join().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].word, "Dutch oven");
        assert_eq!(seen[1].word, "sop up");
        assert!(stats.provider_ms >= stats.ttft_ms);
    }

    #[test]
    fn parses_last_line_without_newline() {
        let (url, server) = stub(
            "200 OK",
            vec![sse(r#"{"word":"Dutch oven","gloss":"x"}"#)],
            Duration::from_millis(10),
        );
        let mut seen = Vec::new();
        stream_with_timeout(&cfg(&url), "desc", TIMEOUT, &mut |c| seen.push(c)).unwrap();
        server.join().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].word, "Dutch oven");
    }

    #[test]
    fn fenced_array_is_the_fallback() {
        let (url, server) = stub(
            "200 OK",
            vec![
                sse("```json\n"),
                sse(r#"[{"word":"Dutch oven","gloss":"x"},{"word":"sop up","gloss":"y"}]"#),
                sse("\n```"),
            ],
            Duration::from_millis(10),
        );
        let mut seen = Vec::new();
        stream_with_timeout(&cfg(&url), "desc", TIMEOUT, &mut |c| seen.push(c)).unwrap();
        server.join().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[1].gloss, "y");
    }

    #[test]
    fn skips_invalid_utf8_frame() {
        let mut bad = b"data: {\"choices\":[{\"delta\":{\"content\":\"".to_vec();
        bad.extend_from_slice(&[0xff, 0xfe]);
        bad.extend_from_slice(b"\"}}]}\n\n");
        let (url, server) = stub(
            "200 OK",
            vec![bad, sse("{\"word\":\"Dutch oven\",\"gloss\":\"在被窝里\"}\n")],
            Duration::from_millis(10),
        );
        let mut seen = Vec::new();
        stream_with_timeout(&cfg(&url), "desc", TIMEOUT, &mut |c| seen.push(c)).unwrap();
        server.join().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].word, "Dutch oven");
        assert!(!seen[0].gloss.contains('\u{fffd}'));
        assert!(!seen[0].word.contains('\u{fffd}'));
    }

    #[test]
    fn stops_at_five_candidates() {
        let mut content = String::new();
        for i in 0..7 {
            content.push_str(&format!("{{\"word\":\"w{i}\",\"gloss\":\"g{i}\"}}\n"));
        }
        let (url, server) = stub("200 OK", vec![sse(&content)], Duration::from_millis(10));
        let mut seen = Vec::new();
        stream_with_timeout(&cfg(&url), "desc", TIMEOUT, &mut |c| seen.push(c)).unwrap();
        server.join().unwrap();
        assert_eq!(seen.len(), MAX_CANDIDATES);
        assert_eq!(seen[4].word, "w4");
    }

    #[test]
    fn classifies_provider_status() {
        let (url, server) = stub("500 Internal Server Error", vec![], Duration::ZERO);
        let error = stream_with_timeout(&cfg(&url), "desc", TIMEOUT, &mut |_| {}).unwrap_err();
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
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            thread::sleep(Duration::from_secs(2));
        });
        let url = format!("http://{addr}/v1/chat/completions");
        let started = Instant::now();
        let error =
            stream_with_timeout(&cfg(&url), "desc", Duration::from_millis(200), &mut |_| {})
                .unwrap_err();
        assert!(matches!(error, AiError::Timeout), "{error:?}");
        assert!(started.elapsed() < Duration::from_secs(2));
        server.join().unwrap();
    }

    #[test]
    fn rejects_reply_without_candidates() {
        let (url, server) = stub("200 OK", vec![sse("sorry, I cannot help")], Duration::ZERO);
        let error = stream_with_timeout(&cfg(&url), "desc", TIMEOUT, &mut |_| {}).unwrap_err();
        server.join().unwrap();
        assert!(matches!(error, AiError::Parse(_)), "{error:?}");
    }
}
