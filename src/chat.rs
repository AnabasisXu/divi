//! The chat state machine: provider rounds, tool calls, citations and the SSE
//! response the browser reads.
//!
//! `ai` owns HTTP to the provider and `aitools` owns the dictionary reads; this
//! module owns the loop between them and the event order the client depends on.

use crate::ai::{self, AiConfig, AiError};
use crate::aitools::{self, Citation};
use crate::dict::Dict;
use crate::log;
use crate::state::AppState;
use actix_web::web::Bytes;
use actix_web::{post, web, HttpResponse};
use serde_json::{json, Value};
use std::io::Write;
use std::sync::Arc;
use tokio::sync::mpsc;

/// Frozen request limits: eight turns, two thousand characters each.
const MAX_CHAT_MESSAGES: usize = 8;
pub(crate) const MAX_TURN_CHARS: usize = 2000;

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
    let question = input.turns.last().map(|turn| turn.content.clone()).unwrap_or_default();
    log::event("request", json!({
        "question": question,
        // The whole client context, so a replay does not need the browser.
        "turns": input.turns
            .iter()
            .map(|turn| json!({"role": turn.role, "content": turn.content}))
            .collect::<Vec<_>>(),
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
            if aitools::SEARCH_TOOLS.contains(&call.name.as_str()) {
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
                // The full result the model saw; a digest alone cannot answer
                // why an entry was missing.
                "result": outcome.result.clone(),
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
                    // Concept rows carry a word and a gloss but no entry id, and
                    // an eval still needs to see them; only a row without a word
                    // is unreadable.
                    let word = row.get("word").and_then(Value::as_str)?;
                    Some(json!({
                        "k_id": row.get("k_id").cloned().unwrap_or(Value::Null),
                        "word": word,
                        "dict": row.get("dict").cloned().unwrap_or(Value::Null),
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
pub(crate) async fn ai_chat(body: web::Json<Value>, state: web::Data<AppState>) -> HttpResponse {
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

/// One question through the loop the browser uses: same prompt, tools, rounds
/// and citation order. Prose goes to `out`; tool rows and citations go to
/// `err`, so stdout stays pipeable. With `json`, nothing is streamed and one
/// object carries the answer plus the counters the web `done` event reports.
/// Returns false when the provider failed; the error text is already written.
pub(crate) fn ask(
    cfg: &AiConfig,
    dicts: &[Arc<Dict>],
    question: &str,
    json: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> bool {
    let input = ChatInput {
        turns: vec![Turn {
            role: "user",
            content: question.trim().to_string(),
        }],
        active: None,
    };
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (out_tx, out_rx) = std::sync::mpsc::channel();
    let cfg = cfg.clone();
    let dicts: Vec<Arc<Dict>> = dicts.to_vec();
    // The chat loop expects a blocking context; this thread owns that, and
    // forwards events over a std channel so the async main thread can wait on
    // them without `blocking_recv`.
    std::thread::spawn(move || {
        run_chat(cfg, &dicts, input, tx);
    });
    std::thread::spawn(move || {
        while let Some(msg) = rx.blocking_recv() {
            if out_tx.send(msg).is_err() {
                return;
            }
        }
    });

    let mut answer = String::new();
    let mut citations: Vec<Value> = Vec::new();
    let mut seen: Vec<(usize, u32)> = Vec::new();
    let mut done = Value::Null;
    let mut failure: Option<(String, bool)> = None;
    while let Ok(msg) = out_rx.recv() {
        match msg {
            ChatMsg::Ready => {}
            ChatMsg::Tool(payload) => {
                if !json {
                    let _ = writeln!(err, "{}", tool_line(&payload));
                }
            }
            ChatMsg::Delta(text) => {
                answer.push_str(&text);
                if !json {
                    let _ = write!(out, "{text}");
                    let _ = out.flush();
                }
            }
            ChatMsg::Citation(citation) => {
                if seen.contains(&(citation.dict, citation.k_id)) {
                    continue;
                }
                seen.push((citation.dict, citation.k_id));
                citations.push(json!({
                    "dict": citation.dict,
                    "k_id": citation.k_id,
                    "word": citation.word,
                    "name": citation.name,
                }));
            }
            ChatMsg::Done(payload) => done = payload,
            ChatMsg::Fail { error, partial } => failure = Some((error.message(), partial)),
        }
    }

    if let Some((message, partial)) = failure {
        if json {
            let _ = writeln!(
                out,
                "{}",
                json!({"error": message, "partial": partial, "answer": answer})
            );
        } else {
            let _ = writeln!(err, "prev: {message}");
        }
        return false;
    }
    if json {
        let mut payload = json!({"answer": answer, "citations": citations});
        if let (Value::Object(payload), Value::Object(done)) = (&mut payload, &done) {
            for (key, value) in done {
                payload.insert(key.clone(), value.clone());
            }
        }
        let _ = writeln!(out, "{payload}");
    } else {
        if !answer.ends_with('\n') {
            let _ = writeln!(out);
        }
        if !citations.is_empty() {
            let list: Vec<String> = citations
                .iter()
                .map(|c| {
                    format!(
                        "{}（{}）",
                        c["word"].as_str().unwrap_or(""),
                        c["name"].as_str().unwrap_or("")
                    )
                })
                .collect();
            let _ = writeln!(err, "引用：{}", list.join("；"));
        }
    }
    true
}

/// One line for a tool row, the same shape the panel renders: name plus the
/// outcome summary when the tool reported one.
fn tool_line(payload: &Value) -> String {
    let name = payload["name"].as_str().unwrap_or("tool");
    match payload["summary"].as_str() {
        Some(summary) if !summary.is_empty() => format!("{name} · {summary}"),
        _ => name.to_string(),
    }
}

#[cfg(test)]
mod tests {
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

        // Concept rows have no entry id; dropping them hid every reverse lookup
        // from the eval log.
        let concept = aitools::Outcome {
            ok: true,
            result: json!({"ok": true, "data": {
                "items": [
                    {"word": "人穷嘴碎", "gloss": "穷人话多"},
                    {"word": "穷而后工", "gloss": "越穷越会写"},
                ],
                "total": 2,
            }}),
            summary: String::new(),
            citations: Vec::new(),
        };
        let digest = item_digest(&concept);
        assert_eq!(digest["items"].as_array().unwrap().len(), 2);
        assert_eq!(digest["items"][0]["word"], "人穷嘴碎");
        assert_eq!(digest["items"][0]["k_id"], Value::Null);
    }

    #[test]
    fn ask_streams_the_answer_and_lists_tools() {
        let first = json!({"choices": [{"message": {
            "content": "",
            "tool_calls": [{"id": "call_1", "type": "function", "function": {
                "name": "list_dictionaries", "arguments": "{}"}}]
        }}]});
        let second = format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({"choices": [{"delta": {"content": "答案"}}]})
        )
        .into_bytes();
        let (url, _seen, server) = stub(vec![
            ("application/json", first.to_string().into_bytes()),
            ("text/event-stream", second.to_vec()),
        ]);
        let mut out = Vec::new();
        let mut err = Vec::new();
        let ok = ask(&config(url), &[], "有哪些词典", false, &mut out, &mut err);
        server.join().unwrap();
        assert!(ok);
        assert_eq!(String::from_utf8(out).unwrap(), "答案\n");
        assert!(String::from_utf8(err).unwrap().contains("list_dictionaries · "));
    }

    #[test]
    fn ask_json_reports_the_web_done_counters() {
        let first = json!({"choices": [{"message": {
            "content": "",
            "tool_calls": [{"id": "call_1", "type": "function", "function": {
                "name": "list_dictionaries", "arguments": "{}"}}]
        }}]});
        let second = format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({"choices": [{"delta": {"content": "答案"}}]})
        )
        .into_bytes();
        let (url, _seen, server) = stub(vec![
            ("application/json", first.to_string().into_bytes()),
            ("text/event-stream", second.to_vec()),
        ]);
        let mut out = Vec::new();
        let mut err = Vec::new();
        let ok = ask(&config(url), &[], "有哪些词典", true, &mut out, &mut err);
        server.join().unwrap();
        assert!(ok);
        let reply: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(reply["answer"], "答案");
        assert_eq!(reply["rounds"], 2);
        assert_eq!(reply["tool_calls"], 1);
        assert!(reply["total_ms"].is_number());
    }

    #[test]
    fn ask_fails_when_the_provider_is_unreachable() {
        let cfg = config("http://127.0.0.1:1/v1/chat/completions".to_string());
        let mut out = Vec::new();
        let mut err = Vec::new();
        let ok = ask(&cfg, &[], "问题", false, &mut out, &mut err);
        assert!(!ok);
        assert!(String::from_utf8(err).unwrap().contains("prev: "));
    }
}
