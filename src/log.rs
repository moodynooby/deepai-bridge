//! JSONL request/failure journal.
//!
//! Metadata (model, tool names, per-account attempts, status, error) is always
//! written when enabled. Request/response bodies are opt-in
//! (`BRIDGE_LOG_BODIES=1`): a chat body is the whole conversation, tool
//! results included. `api-key` never reaches a log line — it lives in request
//! headers only.

use axum::body::Bytes;
use axum::response::Response;
use chrono::Local;
use futures_util::Stream;
use serde_json::{Map, Value};
use std::io::Write;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::task::{Context, Poll};
use std::time::Instant;

const MAX_LOG_BYTES: u64 = 10 * 1024 * 1024;
const BODY_CAP: usize = 64 * 1024;
const STREAM_CAP: usize = 4 * 1024 * 1024;
const SNIPPET_CAP: usize = 500;
const TOOL_CAP: usize = 50;

struct Sink {
    path: std::path::PathBuf,
    file: std::fs::File,
    written: u64,
}

static SINK: OnceLock<Mutex<Sink>> = OnceLock::new();
static BODIES: AtomicBool = AtomicBool::new(false);

/// Marker inserted into handler responses so the HTTP middleware does not
/// log a second line for the same request.
#[derive(Clone, Copy)]
pub struct Logged;

/// Context/token-limit wording as surfaced by the bridge and upstream.
pub fn context_error(msg: &str) -> bool {
    const WORDS: &[&str] = &[
        "context length",
        "context_length",
        "context window",
        "maximum context",
        "exceeds the context",
        "too many tokens",
        "prompt is too long",
        "input is too long",
        "token limit",
    ];
    let lower = msg.to_lowercase();
    WORDS.iter().any(|w| lower.contains(w))
}

/// Bridge-level event outside a request (account load, state write).
pub fn warn(source: &str, msg: &str) {
    let mut line = Map::new();
    line.insert("kind".into(), Value::String("bridge".into()));
    line.insert("source".into(), Value::String(source.to_string()));
    line.insert("error".into(), Value::String(cap_chars(msg, SNIPPET_CAP)));
    emit(line);
}

/// Open the journal from `BRIDGE_LOG_FILE`. The default is per listener
/// (`~/.cache/deepai-transport/bridge-<port>.jsonl`) because the 8798 and
/// 8799 services are separate processes and would fight over one rotating file.
/// `BRIDGE_LOG=0` disables it.
pub fn init_from_env(listen: &str) -> Option<(String, bool)> {
    if std::env::var("BRIDGE_LOG").is_ok_and(|v| v == "0") {
        return None;
    }
    let home = std::env::var("HOME").unwrap_or_default();
    let port = listen.rsplit(':').next().unwrap_or("8899");
    let path = std::path::PathBuf::from(
        std::env::var("BRIDGE_LOG_FILE")
            .unwrap_or_else(|_| format!("{home}/.cache/deepai-transport/bridge-{port}.jsonl")),
    );
    let bodies = std::env::var("BRIDGE_LOG_BODIES").is_ok_and(|v| v == "1");
    BODIES.store(bodies, Ordering::Relaxed);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .ok()?;
    let written = file.metadata().map(|m| m.len()).unwrap_or(0);
    let _ = SINK.set(Mutex::new(Sink {
        path: path.clone(),
        file,
        written,
    }));
    Some((path.display().to_string(), bodies))
}

fn bodies_enabled() -> bool {
    BODIES.load(Ordering::Relaxed)
}

/// Redacted, size-capped view of a JSON body.
fn body_value(data: &[u8]) -> Value {
    if !bodies_enabled() {
        return Value::Null;
    }
    let truncated = data.len() > BODY_CAP;
    let slice = &data[..data.len().min(BODY_CAP)];
    let mut v = serde_json::from_slice::<Value>(slice)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(slice).into_owned()));
    if truncated {
        if let Some(s) = v.as_str() {
            v = Value::String(format!("{s}\n…(truncated at {BODY_CAP} bytes)"));
        }
    }
    v
}

fn cap_chars(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        s.chars().take(n).collect::<String>() + "…"
    }
}

fn emit(mut line: Map<String, Value>) {
    let Some(lock) = SINK.get() else { return };
    let Ok(mut sink) = lock.lock() else { return };
    line.insert("ts".into(), Value::String(Local::now().to_rfc3339()));
    let mut bytes = serde_json::to_vec(&Value::Object(line)).unwrap_or_default();
    bytes.push(b'\n');
    if sink.file.write_all(&bytes).is_err() {
        return;
    }
    sink.written += bytes.len() as u64;
    if sink.written > MAX_LOG_BYTES {
        let mut bak = sink.path.clone().into_os_string();
        bak.push(".1");
        // eprintln, not emit(): warn() would re-enter this sink.
        if let Err(e) = std::fs::rename(&sink.path, std::path::PathBuf::from(bak)) {
            eprintln!("[log] rotate failed: {e}");
        } else if let Ok(f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&sink.path)
        {
            sink.file = f;
            sink.written = 0;
        }
    }
}

static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// One log line per handled request, written on drop even on early returns.
pub struct ReqLog {
    on: bool,
    id: u64,
    route: &'static str,
    start: Instant,
    fields: Map<String, Value>,
    attempts: Vec<Value>,
    tools_offered: usize,
    body_in: Value,
    body_out: Value,
}

impl ReqLog {
    pub fn new(route: &'static str) -> Self {
        ReqLog {
            on: SINK.get().is_some(),
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            route,
            start: Instant::now(),
            fields: Map::new(),
            attempts: Vec::new(),
            tools_offered: 0,
            body_in: Value::Null,
            body_out: Value::Null,
        }
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn tools_offered(&self) -> usize {
        self.tools_offered
    }

    pub fn set(&mut self, key: &str, value: impl Into<Value>) {
        if self.on {
            self.fields.insert(key.to_string(), value.into());
        }
    }

    pub fn set_error(&mut self, msg: &str) {
        if !self.on {
            return;
        }
        if context_error(msg) {
            self.fields
                .insert("context_exceeded".into(), Value::Bool(true));
        }
        self.fields
            .insert("error".into(), Value::String(cap_chars(msg, SNIPPET_CAP)));
    }

    /// Request metadata: message/tool counts and the tool names the client
    /// offered. Args are never inspected.
    pub fn inspect_request(&mut self, payload: &Value) {
        if !self.on {
            return;
        }
        let msgs = payload.get("messages").and_then(|m| m.as_array());
        let n_msgs = msgs.map(|m| m.len()).unwrap_or(0);
        let n_tool_msgs = msgs
            .map(|m| {
                m.iter()
                    .filter(|x| x.get("role").and_then(|r| r.as_str()) == Some("tool"))
                    .count()
            })
            .unwrap_or(0);
        self.set("n_msgs", n_msgs as u64);
        self.set("n_tool_msgs", n_tool_msgs as u64);
        self.tools_offered = payload
            .get("tools")
            .and_then(|t| t.as_array())
            .map(|t| t.len())
            .unwrap_or(0);
        if let Some(choice) = payload.get("tool_choice") {
            self.set("tool_choice", choice.clone());
        }
        let names: Vec<Value> = payload
            .get("tools")
            .and_then(|t| t.as_array())
            .map(|tools| {
                tools
                    .iter()
                    .filter_map(|t| t.pointer("/function/name").and_then(|n| n.as_str()))
                    .take(TOOL_CAP)
                    .map(|n| Value::String(n.to_string()))
                    .collect()
            })
            .unwrap_or_default();
        self.set("tools", Value::Array(names));
    }

    pub fn set_input(&mut self, body: &[u8]) {
        if self.on {
            self.body_in = body_value(body);
        }
    }

    pub fn attempt(
        &mut self,
        label: &str,
        status: u16,
        class: &str,
        ms: u64,
        snippet: Option<&str>,
    ) {
        if !self.on {
            return;
        }
        let mut a = Map::new();
        a.insert("label".into(), Value::String(label.to_string()));
        a.insert("status".into(), Value::from(status));
        a.insert("class".into(), Value::String(class.to_string()));
        a.insert("ms".into(), Value::from(ms));
        if let Some(s) = snippet {
            a.insert("snippet".into(), Value::String(cap_chars(s, SNIPPET_CAP)));
        }
        self.attempts.push(Value::Object(a));
    }

    pub fn attempt_skipped(&mut self, label: &str) {
        self.attempt(label, 0, "skipped_marked", 0, None);
    }

    /// Pull finish_reason / emitted tool names / usage out of a completion.
    pub fn completion(&mut self, data: &[u8]) {
        if !self.on {
            return;
        }
        if let Ok(v) = serde_json::from_slice::<Value>(data) {
            inspect_completion(&v, &mut self.fields);
        }
        let emitted = self
            .fields
            .get("tool_calls")
            .and_then(|t| t.as_array())
            .is_some_and(|a| !a.is_empty());
        if let Some(o) = tool_outcome(self.tools_offered, emitted, None) {
            self.fields
                .insert("tool_outcome".into(), Value::String(o.into()));
        }
        self.body_out = body_value(data);
    }

    /// Record the response status and let drop write the line.
    pub fn done(mut self, mut resp: Response) -> Response {
        if self.on {
            let status = resp.status().as_u16();
            self.set("status", status as u64);
            // Error paths never reach completion(): classify here so a
            // tools-offered request that died pre-model is one jq filter.
            if status >= 400 && !self.fields.contains_key("tool_outcome") {
                if let Some(o) = tool_outcome(self.tools_offered, false, Some("no_response")) {
                    self.fields
                        .insert("tool_outcome".into(), Value::String(o.into()));
                }
            }
            resp.extensions_mut().insert(Logged);
        }
        resp
    }
}

impl Drop for ReqLog {
    fn drop(&mut self) {
        if !self.on {
            return;
        }
        let mut line = Map::new();
        line.insert("kind".into(), Value::String("request".into()));
        line.insert("id".into(), Value::from(self.id));
        line.insert("route".into(), Value::String(self.route.into()));
        line.insert(
            "latency_ms".into(),
            Value::from(self.start.elapsed().as_millis().min(u64::MAX as u128) as u64),
        );
        let attempts = if self.attempts.is_empty() {
            Value::Null
        } else {
            Value::Array(std::mem::take(&mut self.attempts))
        };
        line.insert("attempts".into(), attempts);
        if !self.body_in.is_null() {
            line.insert("body_in".into(), std::mem::take(&mut self.body_in));
        }
        if !self.body_out.is_null() {
            line.insert("body_out".into(), std::mem::take(&mut self.body_out));
        }
        for (k, v) in std::mem::take(&mut self.fields) {
            line.insert(k, v);
        }
        emit(line);
    }
}

/// One-field tool-call verdict for a request that offered tools: `emitted` (model called), `silent` (model answered in text), `no_response` (never reached a completion), or the stream failure kind. None when no tools were offered.
fn tool_outcome(
    offered: usize,
    emitted: bool,
    failure: Option<&'static str>,
) -> Option<&'static str> {
    if offered == 0 {
        return None;
    }
    if let Some(f) = failure {
        return Some(f);
    }
    Some(if emitted { "emitted" } else { "silent" })
}

fn inspect_completion(v: &Value, fields: &mut Map<String, Value>) {
    if let Some(choice) = v.get("choices").and_then(|c| c.get(0)) {
        if let Some(fr) = choice.get("finish_reason").and_then(|f| f.as_str()) {
            fields.insert("finish_reason".into(), Value::String(fr.to_string()));
        }
        let names: Vec<Value> = choice
            .pointer("/message/tool_calls")
            .and_then(|t| t.as_array())
            .map(|calls| {
                calls
                    .iter()
                    .filter_map(|c| c.pointer("/function/name").and_then(|n| n.as_str()))
                    .take(TOOL_CAP)
                    .map(|n| Value::String(n.to_string()))
                    .collect()
            })
            .unwrap_or_default();
        if !names.is_empty() {
            fields.insert("tool_calls_n".into(), Value::from(names.len()));
            fields.insert("tool_calls".into(), Value::Array(names));
        }
    }
    if v.get("usage").is_some_and(|u| u.is_object()) {
        fields.insert("usage".into(), v["usage"].clone());
    }
}

/// Tee an SSE body: count bytes, keep the head for parsing, log on end.
///
/// The captured prefix is parsed only once, when the stream finishes, so the
/// hot path stays a copy.
pub struct Tap<S> {
    inner: Pin<Box<S>>,
    id: u64,
    model: String,
    tools_offered: usize,
    start: Instant,
    buf: Vec<u8>,
    total: u64,
    truncated: bool,
    saw_done: bool,
    transport_error: Option<String>,
}

fn saw_marker(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

pub fn tap_stream<S>(stream: S, id: u64, model: String, tools_offered: usize) -> Tap<S>
where
    S: Stream<Item = Result<Bytes, std::io::Error>>,
{
    Tap {
        inner: Box::pin(stream),
        id,
        model,
        tools_offered,
        start: Instant::now(),
        buf: Vec::new(),
        total: 0,
        truncated: false,
        saw_done: false,
        transport_error: None,
    }
}

impl<S> Stream for Tap<S>
where
    S: Stream<Item = Result<Bytes, std::io::Error>>,
{
    type Item = S::Item;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        match this.inner.as_mut().poll_next(cx) {
            Poll::Ready(Some(Ok(b))) => {
                this.total += b.len() as u64;
                if !this.saw_done && saw_marker(&b, b"[DONE]") {
                    this.saw_done = true;
                }
                if this.buf.len() < STREAM_CAP {
                    let take = (STREAM_CAP - this.buf.len()).min(b.len());
                    this.buf.extend_from_slice(&b[..take]);
                    if take < b.len() {
                        this.truncated = true;
                    }
                } else if !b.is_empty() {
                    this.truncated = true;
                }
                Poll::Ready(Some(Ok(b)))
            }
            Poll::Ready(Some(Err(e))) => {
                this.transport_error = Some(cap_chars(&e.to_string(), SNIPPET_CAP));
                Poll::Ready(Some(Err(e)))
            }
            Poll::Pending => Poll::Pending,
            Poll::Ready(None) => Poll::Ready(None),
        }
    }
}

impl<S> Drop for Tap<S> {
    fn drop(&mut self) {
        if SINK.get().is_none() {
            return;
        }
        let mut line = Map::new();
        line.insert("kind".into(), Value::String("stream_end".into()));
        line.insert("id".into(), Value::from(self.id));
        line.insert("model".into(), Value::String(self.model.clone()));
        line.insert("bytes_out".into(), Value::from(self.total));
        line.insert("truncated".into(), Value::Bool(self.truncated));
        line.insert(
            "latency_ms".into(),
            Value::from(self.start.elapsed().as_millis().min(u64::MAX as u128) as u64),
        );
        let saw_error = !self.truncated && saw_marker(&self.buf, b"\"error\"");
        let stream_error = if saw_error {
            in_band_error(&self.buf)
        } else {
            None
        };
        if !self.truncated {
            // An error event is not a completion: don't let the aggregate's
            // default finish_reason ("stop") claim one.
            if stream_error.is_none() {
                if let Ok(v) = serde_json::from_slice::<Value>(&crate::sse::aggregate(&self.buf)) {
                    inspect_completion(&v, &mut line);
                }
            }
            if bodies_enabled() {
                line.insert("body_out".into(), body_value(&self.buf));
            }
        }
        let completed =
            stream_error.is_none() && (self.saw_done || line.get("finish_reason").is_some());
        line.insert("completed".into(), Value::Bool(completed));
        let failure = if self.transport_error.is_some() || stream_error.is_some() {
            Some("stream_error")
        } else if !completed {
            Some("aborted")
        } else {
            None
        };
        match (&self.transport_error, stream_error) {
            (Some(e), _) => {
                line.insert("error".into(), Value::String(e.clone()));
            }
            (None, Some(e)) => {
                if context_error(&e) {
                    line.insert("context_exceeded".into(), Value::Bool(true));
                }
                line.insert("stream_error".into(), Value::String(e));
            }
            (None, None) if !completed => {
                line.insert("aborted".into(), Value::Bool(true));
            }
            _ => {}
        }
        let emitted = line.get("tool_calls").is_some();
        if let Some(o) = tool_outcome(self.tools_offered, emitted, failure) {
            line.insert("tool_outcome".into(), Value::String(o.into()));
        }
        emit(line);
    }
}

/// First SSE event carrying an `error` object, as message text.
fn in_band_error(buf: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(buf);
    for line in text.lines() {
        let Some(payload) = line.trim().strip_prefix("data:") else {
            continue;
        };
        let payload = payload.trim();
        if !payload.starts_with('{') || !payload.contains("\"error\"") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(payload) else {
            continue;
        };
        let Some(err) = v.get("error") else { continue };
        if err.is_null() {
            continue;
        }
        let msg = err
            .get("message")
            .and_then(|m| m.as_str())
            .or_else(|| err.as_str())
            .unwrap_or("error event");
        return Some(cap_chars(msg, SNIPPET_CAP));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::stream;

    // No sink is installed in tests, so this only checks the tee itself.
    #[tokio::test]
    async fn tap_passes_bytes_through_and_captures() {
        use futures_util::StreamExt;
        let chunk = br#"data: {"choices":[{"delta":{"content":"hi"}}]}

"#;
        let items = vec![
            Ok(Bytes::from_static(chunk)),
            Ok(Bytes::from_static(b"data: [DONE]\n\n")),
        ];
        let total: usize = items.iter().map(|b| b.as_ref().unwrap().len()).sum();
        let mut tap = tap_stream(stream::iter(items), 7, "m".into(), 1);
        while let Some(item) = tap.next().await {
            assert!(item.is_ok());
        }
        assert_eq!(tap.total as usize, total);
        assert_eq!(tap.buf.len(), total);
        assert!(!tap.truncated);
    }

    #[test]
    fn tool_outcome_classifies() {
        assert_eq!(tool_outcome(0, true, None), None);
        assert_eq!(tool_outcome(3, true, None), Some("emitted"));
        assert_eq!(tool_outcome(3, false, None), Some("silent"));
        assert_eq!(
            tool_outcome(3, true, Some("stream_error")),
            Some("stream_error")
        );
        assert_eq!(
            tool_outcome(3, false, Some("no_response")),
            Some("no_response")
        );
    }

    #[test]
    fn context_wording_is_detected() {
        assert!(context_error(
            "This model's maximum context length is 200000 tokens"
        ));
        assert!(context_error("context_length_exceeded"));
        assert!(context_error("the prompt is too long"));
        assert!(!context_error("rate limit exceeded"));
    }

    #[test]
    fn in_band_error_is_extracted() {
        let raw = b"data: {\"choices\":[{\"delta\":{}}]}\n\ndata: {\"error\":{\"message\":\"upstream overloaded\"}}\n\n";
        assert_eq!(in_band_error(raw).as_deref(), Some("upstream overloaded"));
        let clean = b"data: {\"choices\":[]}\n\ndata: [DONE]\n\n";
        assert_eq!(in_band_error(clean), None);
    }
}
