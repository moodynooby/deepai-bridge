//! Legitimate OpenAI-compatible HTTP bridge backed by DeepAI Code's official
//! orchestration WebSocket (`deepai auth session issue` + `ws://127.0.0.1:3773/ws`).

use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path as AxumPath, State};
use axum::http::{header, HeaderValue, Method, StatusCode, Uri};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use futures_util::{SinkExt, StreamExt};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot, Mutex, Notify};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message;
use uuid::Uuid;

const TERMINAL_RUN_STATUSES: &[&str] = &["completed", "failed", "interrupted", "cancelled"];
const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;
const WS_MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
const LOG_ROTATE_BYTES: u64 = 10 * 1024 * 1024;
const LOG_BODY_CAP: usize = 64 * 1024;

fn home_dir() -> PathBuf {
    env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
}

fn env_or(key: &str, default: impl FnOnce() -> String) -> String {
    env::var(key).unwrap_or_else(|_| default())
}

fn env_i64(key: &str, default: i64) -> i64 {
    env::var(key)
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(default)
}

#[derive(Clone)]
struct Config {
    bind_host: String,
    bind_port: u16,
    deepai_bin: String,
    models_json: PathBuf,
    log_file: PathBuf,
    state_file: PathBuf,
    default_model: String,
    fallback_model: String,
    quota_min_secs: i64,
    overload_first_secs: i64,
    overload_repeat_secs: i64,
    model_deny_secs: i64,
    queue_timeout_secs: i64,
    strict_tools: bool,
    log_bodies: bool,
}

impl Config {
    fn from_env() -> Self {
        let home = home_dir();
        let bind_host = env_or("ORCH_BRIDGE_HOST", || "127.0.0.1".to_string());
        let bind_port: u16 = env::var("ORCH_BRIDGE_PORT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(8899);
        let deepai_bin = env_or("DEEPAI_BIN", || {
            home.join(".deepai-code/bin/deepai")
                .to_string_lossy()
                .into_owned()
        });
        let models_json = PathBuf::from(env_or("DEEPAI_MODELS_JSON", || {
            home.join(".deepai-code/userdata/deepai/pi/deepai/models.json")
                .to_string_lossy()
                .into_owned()
        }));
        let log_file = PathBuf::from(env_or("ORCH_BRIDGE_LOG_FILE", || {
            home.join(format!(".cache/deepai-transport/orch-bridge-{bind_port}.jsonl"))
                .to_string_lossy()
                .into_owned()
        }));
        let state_file = PathBuf::from(env_or("ORCH_BRIDGE_STATE_FILE", || {
            home.join(".cache/deepai-transport/orch-bridge-state.json")
                .to_string_lossy()
                .into_owned()
        }));
        let default_model = env_or("DEEPAI_DEFAULT_MODEL", || {
            "nemotron-3.5-lightning-free".to_string()
        });
        let fallback_model = env_or("DEEPAI_FALLBACK_MODEL", String::new);
        Self {
            bind_host,
            bind_port,
            deepai_bin,
            models_json,
            log_file,
            state_file,
            default_model,
            fallback_model,
            quota_min_secs: env_i64("DEEPAI_QUOTA_MIN_SECONDS", 86_400),
            overload_first_secs: env_i64("DEEPAI_OVERLOAD_FIRST_SECONDS", 43_200),
            overload_repeat_secs: env_i64("DEEPAI_OVERLOAD_REPEAT_SECONDS", 21_600),
            model_deny_secs: env_i64("DEEPAI_MODEL_DENY_SECONDS", 3_600),
            queue_timeout_secs: env_i64("DEEPAI_QUEUE_TIMEOUT_SECONDS", 300),
            strict_tools: env::var("BRIDGE_STRICT_TOOLS").as_deref() == Ok("1"),
            log_bodies: env::var("BRIDGE_LOG_BODIES").as_deref() == Ok("1"),
        }
    }
}

fn unix_ts() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn now_epoch() -> i64 {
    unix_ts() as i64
}

fn rotate_log_if_needed(path: &PathBuf) {
    if let Ok(meta) = fs::metadata(path) {
        if meta.len() >= LOG_ROTATE_BYTES {
            let mut backup = path.as_os_str().to_os_string();
            backup.push(".1");
            let _ = fs::rename(path, PathBuf::from(backup));
        }
    }
}

fn cap_str(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…[truncated]", &s[..end])
}

fn log_jsonl(cfg: &Config, entry: &Value) {
    if env::var("BRIDGE_LOG").as_deref() == Ok("0") {
        return;
    }
    if let Some(parent) = cfg.log_file.parent() {
        let _ = fs::create_dir_all(parent);
    }
    rotate_log_if_needed(&cfg.log_file);
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&cfg.log_file)
    {
        if let Ok(line) = serde_json::to_string(entry) {
            let _ = writeln!(f, "{line}");
        }
    }
}

#[derive(Clone, Debug)]
struct Profile {
    label: String,
    base_dir: String,
    ws_url: String,
}

fn discover_profiles() -> Vec<Profile> {
    let env_base = env::var("DEEPAI_BASE_DIR").unwrap_or_default();
    let env_base = env_base.trim().to_string();
    let env_ws = env::var("DEEPAI_WS_URL").unwrap_or_default();
    let env_ws = env_ws.trim().to_string();
    if !env_base.is_empty() && !env_ws.is_empty() {
        return vec![Profile {
            label: "env".to_string(),
            base_dir: env_base,
            ws_url: env_ws,
        }];
    }

    let home = home_dir();
    let mut profiles = vec![Profile {
        label: "default".to_string(),
        base_dir: home.join(".deepai-code").to_string_lossy().into_owned(),
        ws_url: "ws://127.0.0.1:3773/ws?orchestrationProtocol=2".to_string(),
    }];

    let accounts_dir = home.join(".local/share/deepai-accounts");
    let mut next_port: u16 = 3774;
    if accounts_dir.is_dir() {
        if let Ok(entries) = fs::read_dir(&accounts_dir) {
            let mut dirs: Vec<PathBuf> = entries
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.is_dir())
                .collect();
            dirs.sort();
            for d in dirs {
                let mut port: Option<u16> = None;
                let pf = d.join(".orch-port");
                if pf.exists() {
                    if let Ok(raw) = fs::read_to_string(&pf) {
                        port = raw.trim().parse::<u16>().ok();
                    }
                }
                let port = port.unwrap_or(next_port);
                if port >= next_port {
                    next_port = port.saturating_add(1);
                }
                let label = d
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("account")
                    .to_string();
                profiles.push(Profile {
                    label,
                    base_dir: d.to_string_lossy().into_owned(),
                    ws_url: format!("ws://127.0.0.1:{port}/ws?orchestrationProtocol=2"),
                });
            }
        }
    }

    let active_file = home.join(".cache/deepai-transport/active-account.json");
    if let Ok(raw) = fs::read_to_string(&active_file) {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            if let Some(active_label) = v.get("label").and_then(|x| x.as_str()) {
                profiles.sort_by_key(|p| if p.label == active_label { 0 } else { 1 });
            }
        }
    }

    profiles
}

fn active_target() -> (String, String) {
    let profiles = discover_profiles();
    let first = &profiles[0];
    (first.base_dir.clone(), first.ws_url.clone())
}

fn load_models(cfg: &Config) -> Vec<Value> {
    let (base_dir, _) = active_target();
    let mut models_path = PathBuf::from(&base_dir).join("userdata/deepai/pi/deepai/models.json");
    if !models_path.exists() {
        models_path = cfg.models_json.clone();
    }
    if let Ok(raw) = fs::read_to_string(&models_path) {
        if let Ok(data) = serde_json::from_str::<Value>(&raw) {
            if let Some(arr) = data
                .get("providers")
                .and_then(|p| p.get("deepai"))
                .and_then(|d| d.get("models"))
                .and_then(|m| m.as_array())
            {
                let mut out = Vec::new();
                for m in arr {
                    let Some(mid) = m.get("id").and_then(|x| x.as_str()) else {
                        continue;
                    };
                    if mid.is_empty() || mid == "gpt-6.2-astra" {
                        continue;
                    }
                    let ctx = m
                        .get("contextWindow")
                        .and_then(|x| x.as_u64())
                        .unwrap_or(320000);
                    out.push(json!({
                        "id": mid,
                        "object": "model",
                        "created": 1700000000,
                        "owned_by": "deepai",
                        "context_length": ctx,
                    }));
                }
                if !out.is_empty() {
                    return out;
                }
            }
        }
    }
    vec![
        json!({"id": "nemotron-3.5-lightning-free", "object": "model", "created": 1700000000, "owned_by": "deepai"}),
        json!({"id": "deepseek-v4.1-flash", "object": "model", "created": 1700000000, "owned_by": "deepai"}),
        json!({"id": "glm-5.3-flash", "object": "model", "created": 1700000000, "owned_by": "deepai"}),
    ]
}

async fn issue_session(cfg: &Config, base_dir: &str) -> Result<(String, Option<String>), String> {
    if let Ok(tok) = env::var("DEEPAI_WS_TOKEN") {
        if !tok.is_empty() {
            return Ok((tok, None));
        }
    }
    let label = format!("deepai-orch-bridge-{}", cfg.bind_port);
    let output = Command::new(&cfg.deepai_bin)
        .args([
            "auth",
            "session",
            "issue",
            "--base-dir",
            base_dir,
            "--ttl",
            "24h",
            "--label",
            &label,
            "--scope",
            "orchestration:read",
            "--scope",
            "orchestration:operate",
            "--scope",
            "providers:manage",
            "--json",
        ])
        .output()
        .await
        .map_err(|e| format!("Failed to run {}: {e}", cfg.deepai_bin))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "deepai auth session issue failed ({}): {}",
            output.status,
            stderr.trim()
        ));
    }

    let data: Value = serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("Invalid JSON from auth session issue: {e}"))?;
    let token = data
        .get("token")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Missing token in auth session issue output".to_string())?
        .to_string();
    let session_id = data
        .get("sessionId")
        .and_then(|v| v.as_str())
        .map(ToString::to_string);
    Ok((token, session_id))
}

async fn revoke_session(cfg: &Config, session_id: Option<&str>, base_dir: &str) {
    let Some(sid) = session_id else { return };
    let fut = Command::new(&cfg.deepai_bin)
        .args(["auth", "session", "revoke", "--base-dir", base_dir, sid])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    let _ = tokio::time::timeout(Duration::from_secs(3), fut).await;
}

fn extract_message_text(content: Option<&Value>) -> String {
    match content {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => {
            let mut lines = Vec::new();
            for item in arr {
                if let Some(obj) = item.as_object() {
                    if obj.get("type").and_then(|t| t.as_str()) == Some("text") {
                        if let Some(txt) = obj.get("text").and_then(|t| t.as_str()) {
                            lines.push(txt.to_string());
                        }
                    }
                }
            }
            lines.join("\n")
        }
        Some(other) => other.to_string(),
    }
}

fn format_openai_messages(messages: &[Value], tools: Option<&[Value]>) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(tools) = tools {
        if !tools.is_empty() {
            let mut tool_defs = Vec::new();
            for t in tools {
                let fn_val = if t.get("type").and_then(|v| v.as_str()) == Some("function") {
                    t.get("function")
                } else {
                    Some(t)
                };
                let Some(fn_obj) = fn_val.and_then(|v| v.as_object()) else {
                    continue;
                };
                tool_defs.push(json!({
                    "name": fn_obj.get("name").cloned().unwrap_or(Value::Null),
                    "description": fn_obj.get("description").cloned().unwrap_or_else(|| json!("")),
                    "parameters": fn_obj.get("parameters").cloned().unwrap_or_else(|| json!({})),
                }));
            }
            let defs_json = serde_json::to_string(&tool_defs).unwrap_or_else(|_| "[]".to_string());
            parts.push(format!(
                "You are answering through an OpenAI-compatible API.\n\
                 Do NOT execute local tools yourself.\n\
                 If you need to call any of the caller's tools below, emit one or more blocks in this exact format and nothing else:\n\
                 <tool_call>{{\"name\": \"<tool_name>\", \"arguments\": {{<json_args>}}}}</tool_call>\n\n\
                 Available caller tools:\n{defs_json}\n"
            ));
        }
    }

    for m in messages {
        let role = m.get("role").and_then(|r| r.as_str()).unwrap_or("user");
        let content_str = extract_message_text(m.get("content"));
        match role {
            "system" => parts.push(format!("[System]\n{content_str}")),
            "assistant" => {
                let tc_list = m
                    .get("tool_calls")
                    .and_then(|v| v.as_array())
                    .map(|a| a.as_slice())
                    .unwrap_or(&[]);
                if !tc_list.is_empty() {
                    let mut tc_lines = Vec::new();
                    for tc in tc_list {
                        let f = tc.get("function");
                        let name = f
                            .and_then(|x| x.get("name"))
                            .cloned()
                            .unwrap_or(Value::Null);
                        let args = f
                            .and_then(|x| x.get("arguments"))
                            .cloned()
                            .unwrap_or(Value::Null);
                        let payload = json!({"name": name, "arguments": args});
                        tc_lines.push(format!("<tool_call>{payload}</tool_call>"));
                    }
                    let tc_text = tc_lines.join("\n");
                    parts.push(
                        format!("[Assistant]\n{content_str}\n{tc_text}")
                            .trim()
                            .to_string(),
                    );
                } else {
                    parts.push(format!("[Assistant]\n{content_str}"));
                }
            }
            "tool" => {
                let tc_id = m.get("tool_call_id").and_then(|v| v.as_str()).unwrap_or("");
                parts.push(format!("[Tool Result ({tc_id})]\n{content_str}"));
            }
            _ => parts.push(format!("[User]\n{content_str}")),
        }
    }

    parts.join("\n\n")
}

fn tool_call_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)<tool_call>\s*(\{.*?\})\s*</tool_call>").unwrap())
}

fn parse_tool_calls(text: &str) -> (Vec<Value>, String) {
    let re = tool_call_regex();
    let mut calls = Vec::new();
    for cap in re.captures_iter(text) {
        let Ok(obj) = serde_json::from_str::<Value>(&cap[1]) else {
            continue;
        };
        let name = obj
            .get("name")
            .and_then(|v| v.as_str())
            .or_else(|| {
                obj.get("function")
                    .and_then(|f| f.get("name"))
                    .and_then(|v| v.as_str())
            })
            .unwrap_or("");
        if name.is_empty() {
            continue;
        }
        let args = obj.get("arguments").or_else(|| {
            obj.get("function")
                .and_then(|f| f.get("arguments"))
        });
        let args_str = match args {
            Some(Value::String(s)) => s.clone(),
            Some(v) => serde_json::to_string(v).unwrap_or_else(|_| "{}".to_string()),
            None => "{}".to_string(),
        };
        let id = format!("call_{}", &Uuid::new_v4().simple().to_string()[..16]);
        calls.push(json!({
            "id": id,
            "type": "function",
            "function": {
                "name": name,
                "arguments": args_str,
            }
        }));
    }
    let cleaned = re.replace_all(text, "").trim().to_string();
    (calls, cleaned)
}

#[derive(Debug)]
enum ChatEvent {
    Delta(String),
    Done,
    Error(String),
}

struct PoolConn {
    ws_tx: mpsc::UnboundedSender<String>,
    auth_session_id: Option<String>,
    default_project_id: String,
    recv_task: tokio::task::JoinHandle<()>,
}

struct PoolShared {
    rpc_waiters: Mutex<HashMap<String, oneshot::Sender<Value>>>,
    sub_queues: Mutex<HashMap<String, mpsc::UnboundedSender<Value>>>,
    conn: Mutex<Option<PoolConn>>,
}

struct OrchPool {
    cfg: Config,
    label: String,
    base_dir: String,
    ws_url: String,
    connect_lock: Mutex<()>,
    shared: Arc<PoolShared>,
}

impl OrchPool {
    fn new(cfg: Config, label: String, base_dir: String, ws_url: String) -> Arc<Self> {
        Arc::new(Self {
            cfg,
            label,
            base_dir,
            ws_url,
            connect_lock: Mutex::new(()),
            shared: Arc::new(PoolShared {
                rpc_waiters: Mutex::new(HashMap::new()),
                sub_queues: Mutex::new(HashMap::new()),
                conn: Mutex::new(None),
            }),
        })
    }

    async fn is_connected(&self) -> bool {
        self.shared.conn.lock().await.is_some()
    }

    async fn ensure_connected(&self) -> Result<(), String> {
        if self.is_connected().await {
            return Ok(());
        }
        let _guard = self.connect_lock.lock().await;
        if self.is_connected().await {
            return Ok(());
        }

        let (token, auth_session_id) = issue_session(&self.cfg, &self.base_dir).await?;

        let mut req = self
            .ws_url
            .as_str()
            .into_client_request()
            .map_err(|e| format!("Invalid WS URL {}: {e}", self.ws_url))?;
        let auth_val = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|e| format!("Invalid auth header: {e}"))?;
        req.headers_mut().insert(header::AUTHORIZATION, auth_val);

        let mut ws_cfg = WebSocketConfig::default();
        ws_cfg.max_message_size = Some(WS_MAX_MESSAGE_BYTES);
        ws_cfg.max_frame_size = Some(WS_MAX_MESSAGE_BYTES);

        let (ws_stream, _) =
            match tokio_tungstenite::connect_async_with_config(req, Some(ws_cfg), false).await {
                Ok(ok) => ok,
                Err(e) => {
                    revoke_session(&self.cfg, auth_session_id.as_deref(), &self.base_dir).await;
                    return Err(format!("WS connect failed ({}): {e}", self.ws_url));
                }
            };

        let (mut ws_sink, mut ws_source) = ws_stream.split();
        let (ws_tx, mut ws_rx) = mpsc::unbounded_channel::<String>();

        let write_task = tokio::spawn(async move {
            while let Some(txt) = ws_rx.recv().await {
                if ws_sink.send(Message::Text(txt.into())).await.is_err() {
                    break;
                }
            }
            let _ = ws_sink.close().await;
        });

        let shared = Arc::clone(&self.shared);
        let ws_tx_ack = ws_tx.clone();
        let recv_task = tokio::spawn(async move {
            let mut end_err = "WebSocket closed".to_string();
            while let Some(frame) = ws_source.next().await {
                match frame {
                    Ok(Message::Text(txt)) => {
                        let Ok(msg) = serde_json::from_str::<Value>(&txt) else {
                            continue;
                        };
                        let tag = msg.get("_tag").and_then(|v| v.as_str()).unwrap_or("");
                        let rid = msg
                            .get("requestId")
                            .and_then(|v| v.as_str())
                            .map(ToString::to_string);
                        if tag == "Chunk" {
                            if let Some(ref rid_s) = rid {
                                let ack = json!({"_tag": "Ack", "requestId": rid_s}).to_string();
                                let _ = ws_tx_ack.send(ack);
                                if let Some(tx) = shared.rpc_waiters.lock().await.remove(rid_s) {
                                    let _ = tx.send(msg);
                                } else if let Some(sub_tx) =
                                    shared.sub_queues.lock().await.get(rid_s).cloned()
                                {
                                    let _ = sub_tx.send(msg);
                                }
                            }
                        } else if tag == "Exit" {
                            if let Some(ref rid_s) = rid {
                                if let Some(tx) = shared.rpc_waiters.lock().await.remove(rid_s) {
                                    let _ = tx.send(msg);
                                }
                            }
                        }
                    }
                    Ok(Message::Close(_)) => {
                        end_err = "WebSocket closed by peer".to_string();
                        break;
                    }
                    Ok(_) => {}
                    Err(e) => {
                        end_err = format!("WS closed: {e}");
                        break;
                    }
                }
            }
            write_task.abort();
            let err_msg = json!({"_tag": "Error", "error": end_err});
            for (_, tx) in shared.sub_queues.lock().await.drain() {
                let _ = tx.send(err_msg.clone());
            }
            shared.rpc_waiters.lock().await.clear();
            *shared.conn.lock().await = None;
        });

        *self.shared.conn.lock().await = Some(PoolConn {
            ws_tx,
            auth_session_id: auth_session_id.clone(),
            default_project_id: String::new(),
            recv_task,
        });

        match self.load_default_project().await {
            Ok(pid) => {
                if let Some(conn) = self.shared.conn.lock().await.as_mut() {
                    conn.default_project_id = pid;
                }
                Ok(())
            }
            Err(e) => {
                self.close().await;
                Err(e)
            }
        }
    }

    async fn close(&self) {
        let conn_opt = self.shared.conn.lock().await.take();
        if let Some(conn) = conn_opt {
            conn.recv_task.abort();
            drop(conn.ws_tx);
            revoke_session(&self.cfg, conn.auth_session_id.as_deref(), &self.base_dir).await;
        }
    }

    async fn ws_send_raw(&self, payload: &Value) -> Result<(), String> {
        let guard = self.shared.conn.lock().await;
        let conn = guard
            .as_ref()
            .ok_or_else(|| "WebSocket not connected".to_string())?;
        conn.ws_tx
            .send(payload.to_string())
            .map_err(|_| "WebSocket send channel closed".to_string())
    }

    async fn call_rpc(&self, tag: &str, payload: Value) -> Result<Value, String> {
        let rid = Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        self.shared.rpc_waiters.lock().await.insert(rid.clone(), tx);

        let req = json!({
            "_tag": "Request",
            "id": rid,
            "tag": tag,
            "payload": payload,
            "headers": [],
        });
        if let Err(e) = self.ws_send_raw(&req).await {
            self.shared.rpc_waiters.lock().await.remove(&rid);
            return Err(e);
        }

        match tokio::time::timeout(Duration::from_secs(30), rx).await {
            Ok(Ok(val)) => Ok(val),
            Ok(Err(_)) => Err("WS closed while waiting for RPC response".to_string()),
            Err(_) => {
                self.shared.rpc_waiters.lock().await.remove(&rid);
                Err(format!("RPC timeout waiting for {tag}"))
            }
        }
    }

    async fn call(&self, tag: &str, payload: Value) -> Result<Value, String> {
        self.ensure_connected().await?;
        self.call_rpc(tag, payload).await
    }

    async fn load_default_project(&self) -> Result<String, String> {
        let msg = self.call_rpc("orchestration.subscribeShell", json!({})).await?;
        if let Some(values) = msg.get("values").and_then(|v| v.as_array()) {
            for v in values {
                if v.get("kind").and_then(|k| k.as_str()) == Some("snapshot") {
                    if let Some(pid) = v
                        .get("snapshot")
                        .and_then(|s| s.get("projects"))
                        .and_then(|p| p.as_array())
                        .and_then(|arr| arr.first())
                        .and_then(|p| p.get("id"))
                        .and_then(|id| id.as_str())
                    {
                        return Ok(pid.to_string());
                    }
                }
            }
        }

        let cwd = env::current_dir()
            .ok()
            .filter(|p| p.as_os_str() != "/")
            .unwrap_or_else(home_dir);
        let title = cwd
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("bridge")
            .to_string();

        let add_out = Command::new(&self.cfg.deepai_bin)
            .args([
                "project",
                "add",
                "--base-dir",
                &self.base_dir,
                "--title",
                &title,
                &cwd.to_string_lossy(),
            ])
            .output()
            .await
            .map_err(|e| format!("Failed to run {} project add: {e}", self.cfg.deepai_bin))?;
        if !add_out.status.success() {
            let stderr = String::from_utf8_lossy(&add_out.stderr);
            return Err(format!(
                "deepai project add failed ({}): {}",
                add_out.status,
                stderr.trim()
            ));
        }

        let snap2 = self.call_rpc("orchestration.getSnapshot", json!({})).await?;
        if let Some(projects) = snap2
            .pointer("/exit/value/projects")
            .and_then(|v| v.as_array())
        {
            if let Some(pid) = projects
                .first()
                .and_then(|p| p.get("id"))
                .and_then(|v| v.as_str())
            {
                return Ok(pid.to_string());
            }
        }
        Err("deepai project add succeeded but no project appeared in snapshot".to_string())
    }

    async fn default_project_id(&self) -> Result<String, String> {
        self.ensure_connected().await?;
        let guard = self.shared.conn.lock().await;
        guard
            .as_ref()
            .map(|c| c.default_project_id.clone())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "Missing default project ID".to_string())
    }

    fn spawn_chat(
        self: &Arc<Self>,
        model: String,
        prompt_text: String,
        has_tools: bool,
    ) -> mpsc::UnboundedReceiver<ChatEvent> {
        let (tx, rx) = mpsc::unbounded_channel();
        let pool = Arc::clone(self);
        tokio::spawn(async move {
            if let Err(e) = pool.run_chat_inner(&model, &prompt_text, has_tools, &tx).await {
                let _ = tx.send(ChatEvent::Error(e));
            }
        });
        rx
    }

    async fn run_chat_inner(
        self: &Arc<Self>,
        model: &str,
        prompt_text: &str,
        has_tools: bool,
        tx: &mpsc::UnboundedSender<ChatEvent>,
    ) -> Result<(), String> {
        let project_id = self.default_project_id().await?;
        let tid = Uuid::new_v4().to_string();
        let norm_model = if model.contains('/') {
            model.to_string()
        } else {
            format!("deepai/{model}")
        };

        let launch = self
            .call(
                "orchestration.launchThread",
                json!({
                    "commandId": Uuid::new_v4().to_string(),
                    "threadId": tid,
                    "projectId": project_id,
                    "title": "Bridge Request",
                    "generateTitle": false,
                    "modelSelection": {"instanceId": "deepai", "model": norm_model},
                    "runtimeMode": env_or("DEEPAI_ORCH_RUNTIME_MODE", || "full-access".to_string()),
                    "interactionMode": "default",
                    "workspaceStrategy": {"type": "root"},
                }),
            )
            .await?;

        if launch
            .get("exit")
            .and_then(|e| e.get("_tag"))
            .and_then(|t| t.as_str())
            != Some("Success")
        {
            return Err(format!("launchThread failed: {launch}"));
        }

        let sub_id = Uuid::new_v4().to_string();
        let (sub_tx, mut sub_rx) = mpsc::unbounded_channel::<Value>();
        self.shared
            .sub_queues
            .lock()
            .await
            .insert(sub_id.clone(), sub_tx);

        let sub_req = json!({
            "_tag": "Request",
            "id": sub_id,
            "tag": "orchestration.subscribeThread",
            "payload": {"threadId": tid, "requestCompletionMarker": true},
            "headers": [],
        });

        let result = async {
            self.ws_send_raw(&sub_req).await?;

            let msg_res = self
                .call(
                    "orchestration.dispatchCommand",
                    json!({
                        "type": "message.dispatch",
                        "createdBy": "user",
                        "creationSource": "web",
                        "commandId": Uuid::new_v4().to_string(),
                        "threadId": tid,
                        "messageId": Uuid::new_v4().to_string(),
                        "text": prompt_text,
                        "attachments": [],
                        "dispatchMode": {"type": "start_immediately"},
                    }),
                )
                .await?;

            if msg_res
                .get("exit")
                .and_then(|e| e.get("_tag"))
                .and_then(|t| t.as_str())
                != Some("Success")
            {
                return Err(format!("message.dispatch failed: {msg_res}"));
            }

            let mut msg_offsets: HashMap<String, usize> = HashMap::new();
            let mut declined: HashSet<String> = HashSet::new();
            let mut last_error: Option<String> = None;

            loop {
                let item = match tokio::time::timeout(Duration::from_secs(180), sub_rx.recv()).await
                {
                    Ok(Some(v)) => v,
                    Ok(None) => return Err("Subscription channel closed".to_string()),
                    Err(_) => return Err("Timed out waiting for DeepAI Code response".to_string()),
                };

                if item.get("_tag").and_then(|v| v.as_str()) == Some("Error") {
                    let err = item
                        .get("error")
                        .and_then(|v| v.as_str())
                        .unwrap_or("Unknown WS error");
                    return Err(err.to_string());
                }

                let Some(values) = item.get("values").and_then(|v| v.as_array()) else {
                    continue;
                };

                for v in values {
                    if v.get("kind").and_then(|k| k.as_str()) != Some("event") {
                        continue;
                    }
                    let Some(ev) = v.get("event") else { continue };
                    let et = ev.get("type").and_then(|t| t.as_str()).unwrap_or("");
                    let pl = ev.get("payload").unwrap_or(&Value::Null);

                    if et == "turn-item.updated"
                        && pl.get("type").and_then(|t| t.as_str()) == Some("error")
                    {
                        let failure = pl.get("failure").unwrap_or(&Value::Null);
                        let msg = failure
                            .get("message")
                            .and_then(|m| m.as_str())
                            .or_else(|| pl.get("title").and_then(|t| t.as_str()));
                        let diag = failure
                            .get("diagnostic")
                            .and_then(|d| d.get("detail"))
                            .and_then(|d| d.as_str());
                        if let Some(m) = msg {
                            last_error = Some(match diag {
                                Some(d) if !d.is_empty() => format!("{m} ({d})"),
                                _ => m.to_string(),
                            });
                        }
                    } else if matches!(
                        et,
                        "run-attempt.updated"
                            | "node.updated"
                            | "provider-turn.updated"
                            | "provider-session.updated"
                    ) {
                        let err_val = pl
                            .get("errorMessage")
                            .or_else(|| pl.get("error"))
                            .or_else(|| pl.get("failureMessage"))
                            .or_else(|| pl.get("lastError"));
                        if let Some(ev_v) = err_val {
                            if !ev_v.is_null() {
                                let s = if let Some(s) = ev_v.as_str() {
                                    s.to_string()
                                } else if let Some(m) = ev_v.get("message").and_then(|m| m.as_str())
                                {
                                    m.to_string()
                                } else {
                                    ev_v.to_string()
                                };
                                if !s.is_empty() {
                                    last_error = Some(s);
                                }
                            }
                        }
                    }

                    if et == "message.updated"
                        && pl.get("createdBy").and_then(|c| c.as_str()) == Some("agent")
                    {
                        let mid = pl.get("id").and_then(|i| i.as_str()).unwrap_or("").to_string();
                        let txt = pl.get("text").and_then(|t| t.as_str()).unwrap_or("");
                        let prev = *msg_offsets.get(&mid).unwrap_or(&0);
                        if txt.len() > prev && txt.is_char_boundary(prev) {
                            msg_offsets.insert(mid, txt.len());
                            let _ = tx.send(ChatEvent::Delta(txt[prev..].to_string()));
                        }
                    } else if et == "runtime-request.updated"
                        && pl.get("status").and_then(|s| s.as_str()) == Some("pending")
                    {
                        let req_id = pl
                            .get("id")
                            .or_else(|| pl.get("requestId"))
                            .and_then(|r| r.as_str())
                            .map(ToString::to_string);
                        if let Some(rid) = req_id {
                            if declined.insert(rid.clone()) {
                                let decision = if has_tools { "decline" } else { "accept" };
                                let _ = self
                                    .call(
                                        "orchestration.dispatchCommand",
                                        json!({
                                            "type": "runtime-request.respond",
                                            "commandId": Uuid::new_v4().to_string(),
                                            "threadId": tid,
                                            "requestId": rid,
                                            "decision": decision,
                                        }),
                                    )
                                    .await;
                            }
                        }
                    } else if et == "run.updated" {
                        let status = pl.get("status").and_then(|s| s.as_str()).unwrap_or("");
                        if TERMINAL_RUN_STATUSES.contains(&status) {
                            if status == "failed" && msg_offsets.is_empty() {
                                return Err(last_error.unwrap_or_else(|| {
                                    format!("DeepAI Code run failed for model {norm_model}")
                                }));
                            }
                            let _ = tx.send(ChatEvent::Done);
                            return Ok(());
                        }
                    }
                }
            }
        }
        .await;

        self.shared.sub_queues.lock().await.remove(&sub_id);
        let _ = self
            .call(
                "orchestration.dispatchCommand",
                json!({
                    "type": "thread.delete",
                    "commandId": Uuid::new_v4().to_string(),
                    "threadId": tid,
                }),
            )
            .await;

        result
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct HealthRec {
    #[serde(default)]
    state: String,
    #[serde(default)]
    until: i64,
    #[serde(default)]
    strikes: u32,
    #[serde(default)]
    last_error: String,
    #[serde(default)]
    last_ok: i64,
}

fn load_health_map(path: &PathBuf) -> HashMap<String, HealthRec> {
    let Ok(raw) = fs::read_to_string(path) else {
        return HashMap::new();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

fn save_health_map(path: &PathBuf, map: &HashMap<String, HealthRec>) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(map) {
        let _ = fs::write(path, json);
    }
}

fn classify_error(msg: &str) -> &'static str {
    let low = msg.to_ascii_lowercase();
    if low.contains("quota")
        || low.contains("allowance")
        || low.contains("insufficient")
        || low.contains("rate limit")
        || low.contains("429")
    {
        return "quota";
    }
    if low.contains("overload")
        || low.contains("503")
        || low.contains("529")
        || low.contains("capacity")
        || low.contains("temporarily unavailable")
    {
        return "overload";
    }
    if low.contains("session_busy") || low.contains("409") || low.contains("busy") {
        return "session_busy";
    }
    if low.contains("model_not_found")
        || low.contains("not available on this endpoint")
        || low.contains("unknown model")
    {
        return "model_missing";
    }
    if low.contains("context") && (low.contains("length") || low.contains("exceed") || low.contains("token")) {
        return "context_exceeded";
    }
    "error"
}

fn extract_tool_names(tools: Option<&[Value]>) -> Vec<String> {
    let Some(arr) = tools else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|t| {
            t.get("function")
                .and_then(|f| f.get("name"))
                .or_else(|| t.get("name"))
                .and_then(|v| v.as_str())
                .map(ToString::to_string)
        })
        .collect()
}

struct InFlightGuard {
    label: String,
    in_flight: Arc<std::sync::Mutex<HashSet<String>>>,
    notify: Arc<Notify>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if let Ok(mut set) = self.in_flight.lock() {
            set.remove(&self.label);
        }
        self.notify.notify_waiters();
    }
}

struct AppState {
    cfg: Config,
    pools: Mutex<HashMap<String, Arc<OrchPool>>>,
    health: std::sync::Mutex<HashMap<String, HealthRec>>,
    model_deny: std::sync::Mutex<HashMap<(String, String), i64>>,
    in_flight: Arc<std::sync::Mutex<HashSet<String>>>,
    in_flight_notify: Arc<Notify>,
    rr_cursor: std::sync::atomic::AtomicUsize,
}

impl AppState {
    fn new(cfg: Config) -> Self {
        let health = load_health_map(&cfg.state_file);
        Self {
            cfg,
            pools: Mutex::new(HashMap::new()),
            health: std::sync::Mutex::new(health),
            model_deny: std::sync::Mutex::new(HashMap::new()),
            in_flight: Arc::new(std::sync::Mutex::new(HashSet::new())),
            in_flight_notify: Arc::new(Notify::new()),
            rr_cursor: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    async fn get_pools(&self) -> Vec<Arc<OrchPool>> {
        let profiles = discover_profiles();
        let mut map = self.pools.lock().await;
        let mut out = Vec::with_capacity(profiles.len());
        for p in profiles {
            let existing = map.get(&p.label).cloned();
            let pool = match existing {
                Some(pool) if pool.ws_url == p.ws_url && pool.base_dir == p.base_dir => pool,
                _ => {
                    let pool = OrchPool::new(self.cfg.clone(), p.label.clone(), p.base_dir, p.ws_url);
                    map.insert(p.label, Arc::clone(&pool));
                    pool
                }
            };
            out.push(pool);
        }
        out
    }

    fn ordered_pools(&self, pools: &[Arc<OrchPool>]) -> Vec<Arc<OrchPool>> {
        if pools.len() <= 1 {
            return pools.to_vec();
        }
        let n = pools.len();
        let start = self
            .rr_cursor
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            % n;
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            out.push(Arc::clone(&pools[(start + i) % n]));
        }
        out
    }

    fn is_marked(&self, label: &str) -> bool {
        let now = now_epoch();
        let guard = self.health.lock().unwrap();
        guard
            .get(label)
            .is_some_and(|r| !r.state.is_empty() && r.state != "ok" && r.until > now)
    }

    fn is_model_denied(&self, label: &str, model: &str) -> bool {
        let now = now_epoch();
        let mut guard = self.model_deny.lock().unwrap();
        if let Some(&until) = guard.get(&(label.to_string(), model.to_string())) {
            if until > now {
                return true;
            }
            guard.remove(&(label.to_string(), model.to_string()));
        }
        false
    }

    fn mark_model_denied(&self, label: &str, model: &str) {
        if self.cfg.model_deny_secs <= 0 {
            return;
        }
        let until = now_epoch() + self.cfg.model_deny_secs;
        self.model_deny
            .lock()
            .unwrap()
            .insert((label.to_string(), model.to_string()), until);
    }

    fn mark_ok(&self, label: &str) {
        let mut guard = self.health.lock().unwrap();
        let rec = guard.entry(label.to_string()).or_default();
        let changed = !rec.state.is_empty() && rec.state != "ok";
        rec.state = "ok".to_string();
        rec.until = 0;
        rec.strikes = 0;
        rec.last_error.clear();
        rec.last_ok = now_epoch();
        if changed {
            save_health_map(&self.cfg.state_file, &guard);
        }
    }

    fn mark_failure(&self, label: &str, class: &str, err: &str) {
        let now = now_epoch();
        let mut guard = self.health.lock().unwrap();
        let rec = guard.entry(label.to_string()).or_default();
        rec.strikes = rec.strikes.saturating_add(1);
        rec.last_error = cap_str(err, 256);
        match class {
            "quota" => {
                rec.state = "quota".to_string();
                rec.until = now + self.cfg.quota_min_secs.max(60);
            }
            "overload" => {
                rec.state = "overload".to_string();
                let secs = if rec.strikes <= 1 {
                    self.cfg.overload_first_secs
                } else {
                    self.cfg.overload_repeat_secs
                };
                rec.until = now + secs.max(60);
            }
            _ => {}
        }
        if class == "quota" || class == "overload" {
            save_health_map(&self.cfg.state_file, &guard);
        }
    }

    fn try_acquire(&self, label: &str) -> Option<InFlightGuard> {
        let mut set = self.in_flight.lock().unwrap();
        if set.contains(label) {
            return None;
        }
        set.insert(label.to_string());
        Some(InFlightGuard {
            label: label.to_string(),
            in_flight: Arc::clone(&self.in_flight),
            notify: Arc::clone(&self.in_flight_notify),
        })
    }

    async fn close_all(&self) {
        let pools: Vec<Arc<OrchPool>> = self.pools.lock().await.values().cloned().collect();
        for p in pools {
            p.close().await;
        }
    }
}

/// Starts a failover chat run across profiles, returning either an error before the first delta
/// or the first event along with the active receiver, profile label, and in-flight guard.
async fn start_chat_with_failover(
    state: &AppState,
    pools: &[Arc<OrchPool>],
    model: &str,
    prompt_text: &str,
    has_tools: bool,
    attempts: &mut Vec<Value>,
) -> Result<(String, InFlightGuard, Option<String>, mpsc::UnboundedReceiver<ChatEvent>), String> {
    if pools.is_empty() {
        return Err("No DeepAI Code profiles configured".to_string());
    }
    let queue_timeout = Duration::from_secs(state.cfg.queue_timeout_secs.max(0) as u64);
    let deadline = Instant::now() + queue_timeout;
    let mut last_err: Option<String> = None;
    let mut attempted: HashSet<String> = HashSet::new();
    let mut busy_until: HashMap<String, Instant> = HashMap::new();

    loop {
        let ordered = state.ordered_pools(pools);
        let all_marked = ordered.iter().all(|p| state.is_marked(&p.label));
        let mut any_busy = false;

        for pool in ordered {
            if !all_marked && state.is_marked(&pool.label) {
                if !attempted.contains(&pool.label) {
                    attempts.push(json!({"label": pool.label, "class": "skipped_marked"}));
                }
                continue;
            }
            if state.is_model_denied(&pool.label, model) {
                if !attempted.contains(&pool.label) {
                    attempts.push(json!({"label": pool.label, "class": "skipped_model_missing"}));
                }
                continue;
            }
            if busy_until.get(&pool.label).is_some_and(|t| *t > Instant::now()) {
                any_busy = true;
                continue;
            }
            if attempted.contains(&pool.label) {
                continue;
            }
            let Some(guard) = state.try_acquire(&pool.label) else {
                any_busy = true;
                continue;
            };

            attempted.insert(pool.label.clone());
            let t_try = Instant::now();
            let mut rx = pool.spawn_chat(model.to_string(), prompt_text.to_string(), has_tools);
            match rx.recv().await {
                Some(ChatEvent::Delta(d)) => {
                    state.mark_ok(&pool.label);
                    attempts.push(json!({
                        "label": pool.label,
                        "class": "ok",
                        "ms": t_try.elapsed().as_millis() as u64,
                    }));
                    return Ok((pool.label.clone(), guard, Some(d), rx));
                }
                Some(ChatEvent::Done) => {
                    state.mark_ok(&pool.label);
                    attempts.push(json!({
                        "label": pool.label,
                        "class": "ok",
                        "ms": t_try.elapsed().as_millis() as u64,
                    }));
                    return Ok((pool.label.clone(), guard, None, rx));
                }
                Some(ChatEvent::Error(e)) => {
                    drop(guard);
                    let class = classify_error(&e);
                    attempts.push(json!({
                        "label": pool.label,
                        "class": class,
                        "ms": t_try.elapsed().as_millis() as u64,
                        "error": cap_str(&e, 256),
                    }));
                    match class {
                        "quota" | "overload" => state.mark_failure(&pool.label, class, &e),
                        "model_missing" => state.mark_model_denied(&pool.label, model),
                        "session_busy" => {
                            busy_until.insert(pool.label.clone(), Instant::now() + Duration::from_secs(5));
                            any_busy = true;
                        }
                        "context_exceeded" => return Err(e),
                        _ => {}
                    }
                    last_err = Some(e);
                    continue;
                }
                None => {
                    drop(guard);
                    let e = "Chat task exited unexpectedly".to_string();
                    attempts.push(json!({
                        "label": pool.label,
                        "class": "error",
                        "ms": t_try.elapsed().as_millis() as u64,
                        "error": e,
                    }));
                    last_err = Some(e);
                    continue;
                }
            }
        }

        if any_busy && !queue_timeout.is_zero() && Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let wait_for = remaining.min(Duration::from_secs(2));
            let _ = tokio::time::timeout(wait_for, state.in_flight_notify.notified()).await;
            continue;
        }
        break;
    }

    Err(last_err.unwrap_or_else(|| "All DeepAI Code profiles unavailable or busy".to_string()))
}

async fn start_with_model_fallback(
    state: &AppState,
    pools: &[Arc<OrchPool>],
    model: &str,
    prompt_text: &str,
    has_tools: bool,
    attempts: &mut Vec<Value>,
) -> Result<(String, String, InFlightGuard, Option<String>, mpsc::UnboundedReceiver<ChatEvent>), String> {
    match start_chat_with_failover(state, pools, model, prompt_text, has_tools, attempts).await {
        Ok((label, guard, first, rx)) => Ok((model.to_string(), label, guard, first, rx)),
        Err(first_err) => {
            if !state.cfg.fallback_model.is_empty() && model != state.cfg.fallback_model {
                let (label, guard, first, rx) = start_chat_with_failover(
                    state,
                    pools,
                    &state.cfg.fallback_model,
                    prompt_text,
                    has_tools,
                    attempts,
                )
                .await?;
                Ok((state.cfg.fallback_model.clone(), label, guard, first, rx))
            } else {
                Err(first_err)
            }
        }
    }
}

fn json_response(status: StatusCode, body: Value) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

async fn ws_port_reachable(ws_url: &str) -> bool {
    let host_port = ws_url
        .strip_prefix("ws://")
        .or_else(|| ws_url.strip_prefix("wss://"))
        .and_then(|s| s.split('/').next())
        .unwrap_or("");
    if host_port.is_empty() {
        return true;
    }
    matches!(
        tokio::time::timeout(
            Duration::from_millis(150),
            tokio::net::TcpStream::connect(host_port)
        )
        .await,
        Ok(Ok(_))
    )
}

async fn handle_health(State(state): State<Arc<AppState>>) -> Response {
    let pools = state.get_pools().await;
    let mut profile_status = Vec::with_capacity(pools.len());
    let mut any_ok = false;
    let mut last_err: Option<String> = None;

    for p in pools {
        let (p_ok, p_err, account) = if !ws_port_reachable(&p.ws_url).await {
            let e = format!("{} not listening", p.ws_url);
            last_err = Some(e.clone());
            (false, Some(e), Value::Null)
        } else {
            match p.ensure_connected().await {
                Ok(()) => {
                    any_ok = true;
                    let acct = match p
                        .call("deepai.account", json!({"action": "status"}))
                        .await
                    {
                        Ok(v) => v
                            .pointer("/exit/value")
                            .cloned()
                            .unwrap_or(Value::Null),
                        Err(_) => Value::Null,
                    };
                    (true, None, acct)
                }
                Err(e) => {
                    last_err = Some(e.clone());
                    (false, Some(e), Value::Null)
                }
            }
        };
        let ws_conn = p.is_connected().await;
        let rec = state.health.lock().unwrap().get(&p.label).cloned().unwrap_or_default();
        let in_flight = state.in_flight.lock().unwrap().contains(&p.label);
        profile_status.push(json!({
            "label": p.label,
            "ws_connected": ws_conn,
            "ok": p_ok,
            "error": p_err,
            "account": account,
            "health_state": if rec.state.is_empty() { "ok" } else { &rec.state },
            "health_until": rec.until.to_string(),
            "health_strikes": rec.strikes,
            "last_error": rec.last_error,
            "last_ok": rec.last_ok,
            "in_flight": in_flight,
        }));
    }

    let ws_connected = profile_status
        .iter()
        .any(|x| x.get("ws_connected").and_then(|v| v.as_bool()) == Some(true));
    let active_profile = profile_status
        .first()
        .and_then(|x| x.get("label"))
        .and_then(|v| v.as_str())
        .unwrap_or("default");

    let payload = json!({
        "ok": any_ok,
        "mode": "official-orchestration",
        "ws_connected": ws_connected,
        "active_profile": active_profile,
        "strict_tools": state.cfg.strict_tools,
        "models_count": load_models(&state.cfg).len(),
        "profiles": profile_status,
        "error": if any_ok { Value::Null } else { json!(last_err) },
    });

    json_response(
        if any_ok {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        },
        payload,
    )
}

async fn handle_models(State(state): State<Arc<AppState>>) -> Response {
    json_response(
        StatusCode::OK,
        json!({
            "object": "list",
            "data": load_models(&state.cfg),
        }),
    )
}

async fn handle_model_by_id(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let mid = id.strip_prefix("deepai/").unwrap_or(&id);
    for m in load_models(&state.cfg) {
        if m.get("id").and_then(|v| v.as_str()) == Some(mid) {
            return json_response(StatusCode::OK, m);
        }
    }
    json_response(StatusCode::NOT_FOUND, json!({"error": "model_not_found"}))
}

async fn handle_chat_completions(
    State(state): State<Arc<AppState>>,
    body: Bytes,
) -> Response {
    let t0 = Instant::now();
    if body.len() > MAX_BODY_BYTES {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({"error": {"message": "Body exceeds 32 MB", "code": "context_length_exceeded"}}),
        );
    }

    let req: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            let err_str = e.to_string();
            log_jsonl(
                &state.cfg,
                &json!({"ts": unix_ts(), "error": err_str, "ms": t0.elapsed().as_millis() as u64, "status": 500}),
            );
            return json_response(
                StatusCode::BAD_GATEWAY,
                json!({"error": {"message": err_str, "type": "orch_bridge_error"}}),
            );
        }
    };

    let raw_model = req
        .get("model")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(&state.cfg.default_model);
    let model = raw_model.strip_prefix("deepai/").unwrap_or(raw_model).to_string();
    let stream = req.get("stream").and_then(|v| v.as_bool()).unwrap_or(false);
    let tools_vec: Option<Vec<Value>> = req
        .get("tools")
        .and_then(|v| v.as_array())
        .filter(|a| !a.is_empty())
        .cloned();
    let has_tools = tools_vec.is_some();
    let tools_offered = extract_tool_names(tools_vec.as_deref());
    let messages = req
        .get("messages")
        .and_then(|v| v.as_array())
        .map(|a| a.as_slice())
        .unwrap_or(&[]);
    let prompt_text = format_openai_messages(messages, tools_vec.as_deref());

    let cid = format!("chatcmpl-{}", &Uuid::new_v4().simple().to_string()[..16]);
    let created = unix_ts();
    let pools = state.get_pools().await;

    if state.cfg.strict_tools
        && has_tools
        && (pools.is_empty() || pools.iter().all(|p| state.is_marked(&p.label)))
    {
        let msg = format!("no tool-capable DeepAI profile for model {model}");
        log_jsonl(
            &state.cfg,
            &json!({
                "ts": unix_ts(),
                "model": model,
                "tools_offered": tools_offered,
                "error": msg,
                "ms": t0.elapsed().as_millis() as u64,
                "status": 503,
            }),
        );
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"error": {"message": msg, "type": "deepai_tool_key_unavailable"}}),
        );
    }

    let mut attempts = Vec::new();
    let (used_model, used_label, guard, first_delta, mut rx) =
        match start_with_model_fallback(&state, &pools, &model, &prompt_text, has_tools, &mut attempts).await {
            Ok(res) => res,
            Err(err) => {
                let ctx_exceeded = classify_error(&err) == "context_exceeded";
                log_jsonl(
                    &state.cfg,
                    &json!({
                        "ts": unix_ts(),
                        "model": model,
                        "tools_offered": tools_offered,
                        "attempts": attempts,
                        "context_exceeded": ctx_exceeded,
                        "error": err,
                        "ms": t0.elapsed().as_millis() as u64,
                        "status": 502,
                    }),
                );
                return json_response(
                    StatusCode::BAD_GATEWAY,
                    json!({"error": {"message": err, "type": "orch_bridge_error"}}),
                );
            }
        };

    let req_body_log = if state.cfg.log_bodies {
        Some(cap_str(&String::from_utf8_lossy(&body), LOG_BODY_CAP))
    } else {
        None
    };

    if stream {
        let (sse_tx, sse_rx) = mpsc::unbounded_channel::<Result<Event, Infallible>>();
        let cfg = state.cfg.clone();
        let model_for_log = model.clone();
        let used_for_log = used_model.clone();
        let tools_for_log = tools_offered.clone();
        let attempts_for_log = attempts.clone();
        let label_for_log = used_label.clone();

        tokio::spawn(async move {
            let _guard = guard;
            let mut full_text = Vec::new();
            let mut stream_err: Option<String> = None;
            if let Some(d) = first_delta {
                full_text.push(d.clone());
                if !has_tools {
                    let chunk = json!({
                        "id": cid,
                        "object": "chat.completion.chunk",
                        "created": created,
                        "model": used_model,
                        "choices": [{"index": 0, "delta": {"content": d}, "finish_reason": Value::Null}],
                    });
                    let _ = sse_tx.send(Ok(Event::default().data(chunk.to_string())));
                }
                while let Some(ev) = rx.recv().await {
                    match ev {
                        ChatEvent::Delta(d) => {
                            full_text.push(d.clone());
                            if !has_tools {
                                let chunk = json!({
                                    "id": cid,
                                    "object": "chat.completion.chunk",
                                    "created": created,
                                    "model": used_model,
                                    "choices": [{"index": 0, "delta": {"content": d}, "finish_reason": Value::Null}],
                                });
                                let _ = sse_tx.send(Ok(Event::default().data(chunk.to_string())));
                            }
                        }
                        ChatEvent::Done => break,
                        ChatEvent::Error(e) => {
                            stream_err = Some(e);
                            break;
                        }
                    }
                }
            }

            let text_all = full_text.concat();
            let mut finish_reason = "stop";
            let mut tool_calls_n: usize = 0;
            if has_tools {
                let (parsed_calls, cleaned) = parse_tool_calls(&text_all);
                if !parsed_calls.is_empty() {
                    tool_calls_n = parsed_calls.len();
                    finish_reason = "tool_calls";
                    if !cleaned.is_empty() {
                        let c1 = json!({
                            "id": cid,
                            "object": "chat.completion.chunk",
                            "created": created,
                            "model": used_model,
                            "choices": [{"index": 0, "delta": {"content": cleaned}, "finish_reason": Value::Null}],
                        });
                        let _ = sse_tx.send(Ok(Event::default().data(c1.to_string())));
                    }
                    let indexed_calls: Vec<Value> = parsed_calls
                        .into_iter()
                        .enumerate()
                        .map(|(i, mut tc)| {
                            if let Some(obj) = tc.as_object_mut() {
                                obj.insert("index".to_string(), json!(i));
                            }
                            tc
                        })
                        .collect();
                    let c2 = json!({
                        "id": cid,
                        "object": "chat.completion.chunk",
                        "created": created,
                        "model": used_model,
                        "choices": [{"index": 0, "delta": {"tool_calls": indexed_calls}, "finish_reason": "tool_calls"}],
                    });
                    let _ = sse_tx.send(Ok(Event::default().data(c2.to_string())));
                } else {
                    let c1 = json!({
                        "id": cid,
                        "object": "chat.completion.chunk",
                        "created": created,
                        "model": used_model,
                        "choices": [{"index": 0, "delta": {"content": text_all}, "finish_reason": "stop"}],
                    });
                    let _ = sse_tx.send(Ok(Event::default().data(c1.to_string())));
                }
            } else {
                let end_chunk = json!({
                    "id": cid,
                    "object": "chat.completion.chunk",
                    "created": created,
                    "model": used_model,
                    "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
                });
                let _ = sse_tx.send(Ok(Event::default().data(end_chunk.to_string())));
            }
            let _ = sse_tx.send(Ok(Event::default().data("[DONE]")));

            let tool_outcome = if stream_err.is_some() {
                "stream_error"
            } else if text_all.is_empty() && tool_calls_n == 0 {
                "no_response"
            } else if tool_calls_n > 0 {
                "emitted"
            } else {
                "silent"
            };

            let mut entry = json!({
                "ts": unix_ts(),
                "kind": "stream_end",
                "profile": label_for_log,
                "model": model_for_log,
                "used_model": used_for_log,
                "fallback_model": if used_for_log != model_for_log { json!(used_for_log) } else { Value::Null },
                "stream": true,
                "tools_offered": tools_for_log,
                "tool_calls_n": tool_calls_n,
                "tool_outcome": tool_outcome,
                "finish_reason": finish_reason,
                "attempts": attempts_for_log,
                "error": stream_err,
                "ms": t0.elapsed().as_millis() as u64,
                "status": 200,
            });
            if let Some(rb) = req_body_log {
                entry["req_body"] = json!(rb);
            }
            if cfg.log_bodies {
                entry["resp_body"] = json!(cap_str(&text_all, LOG_BODY_CAP));
            }
            log_jsonl(&cfg, &entry);
        });

        let stream = futures_util::stream::unfold(sse_rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        });
        let mut resp = Sse::new(stream)
            .keep_alive(KeepAlive::new().interval(Duration::from_secs(30)))
            .into_response();
        resp.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-cache"),
        );
        return resp;
    }

    let mut full_text = Vec::new();
    if let Some(d) = first_delta {
        full_text.push(d);
        while let Some(ev) = rx.recv().await {
            match ev {
                ChatEvent::Delta(d) => full_text.push(d),
                ChatEvent::Done => break,
                ChatEvent::Error(err) => {
                    drop(guard);
                    log_jsonl(
                        &state.cfg,
                        &json!({
                            "ts": unix_ts(),
                            "profile": used_label,
                            "model": model,
                            "used_model": used_model,
                            "attempts": attempts,
                            "error": err,
                            "ms": t0.elapsed().as_millis() as u64,
                            "status": 502,
                        }),
                    );
                    return json_response(
                        StatusCode::BAD_GATEWAY,
                        json!({"error": {"message": err, "type": "orch_bridge_error"}}),
                    );
                }
            }
        }
    }
    drop(guard);

    let text_all = full_text.concat();
    let mut msg_obj = json!({"role": "assistant", "content": text_all});
    let mut finish = "stop";
    let mut tool_calls_n: usize = 0;
    if has_tools {
        let (parsed_calls, cleaned) = parse_tool_calls(&text_all);
        if !parsed_calls.is_empty() {
            tool_calls_n = parsed_calls.len();
            msg_obj = json!({
                "role": "assistant",
                "content": if cleaned.is_empty() { Value::Null } else { json!(cleaned) },
                "tool_calls": parsed_calls,
            });
            finish = "tool_calls";
        }
    }

    let resp_obj = json!({
        "id": cid,
        "object": "chat.completion",
        "created": created,
        "model": used_model,
        "choices": [{"index": 0, "message": msg_obj, "finish_reason": finish}],
    });

    let tool_outcome = if text_all.is_empty() && tool_calls_n == 0 {
        "no_response"
    } else if tool_calls_n > 0 {
        "emitted"
    } else {
        "silent"
    };

    let mut entry = json!({
        "ts": unix_ts(),
        "profile": used_label,
        "model": model,
        "used_model": used_model,
        "fallback_model": if used_model != model { json!(used_model) } else { Value::Null },
        "stream": false,
        "tools_offered": tools_offered,
        "tool_calls_n": tool_calls_n,
        "tool_outcome": tool_outcome,
        "finish_reason": finish,
        "attempts": attempts,
        "ms": t0.elapsed().as_millis() as u64,
        "status": 200,
    });
    if let Some(rb) = req_body_log {
        entry["req_body"] = json!(rb);
    }
    if state.cfg.log_bodies {
        entry["resp_body"] = json!(cap_str(&text_all, LOG_BODY_CAP));
    }
    log_jsonl(&state.cfg, &entry);

    json_response(StatusCode::OK, resp_obj)
}

async fn handle_not_found(State(state): State<Arc<AppState>>, method: Method, uri: Uri) -> Response {
    log_jsonl(
        &state.cfg,
        &json!({
            "ts": unix_ts(),
            "route": "unhandled",
            "method": method.as_str(),
            "path": uri.path(),
            "status": 404,
        }),
    );
    json_response(StatusCode::NOT_FOUND, json!({"error": "not_found"}))
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

#[tokio::main]
async fn main() {
    let cfg = Config::from_env();
    let addr = format!("{}:{}", cfg.bind_host, cfg.bind_port);

    let state = Arc::new(AppState::new(cfg));

    let app = Router::new()
        .route("/health", get(handle_health))
        .route("/v1/health", get(handle_health))
        .route("/v1/models", get(handle_models))
        .route("/v1/models/{*id}", get(handle_model_by_id))
        .route("/v1/chat/completions", post(handle_chat_completions))
        .fallback(handle_not_found)
        .layer(DefaultBodyLimit::disable())
        .with_state(Arc::clone(&state));

    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .unwrap_or_else(|e| panic!("Failed to bind {addr}: {e}"));

    let _ = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await;

    state.close_all().await;
}
