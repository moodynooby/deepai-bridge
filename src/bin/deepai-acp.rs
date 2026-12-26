//! Legitimate ACP (Agent Client Protocol v1) stdio server for DeepAI Code.
//!
//! Connects to the local DeepAI Code orchestration WebSocket using a scoped bearer
//! session issued by `~/.deepai-code/bin/deepai auth session issue`, driving the
//! official Pi harness inside DeepAI Code with full ACP `session/request_permission`
//! tool-approval forwarding.

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{header, HeaderValue};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message;
use uuid::Uuid;

const TERMINAL_RUN_STATUSES: &[&str] = &["completed", "failed", "interrupted", "cancelled"];
const WS_MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

fn home_dir() -> PathBuf {
    env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
}

fn env_or(key: &str, default: impl FnOnce() -> String) -> String {
    env::var(key).unwrap_or_else(|_| default())
}

fn debug_log(msg: &str) {
    if !env::var("DEEPAI_ACP_DEBUG").unwrap_or_default().is_empty() {
        let mut err = std::io::stderr().lock();
        let _ = writeln!(err, "[deepai-acp] {msg}");
        let _ = err.flush();
    }
}

fn active_target() -> (String, String) {
    let mut base_dir = env::var("DEEPAI_BASE_DIR")
        .unwrap_or_default()
        .trim()
        .to_string();
    let mut ws_url = env::var("DEEPAI_WS_URL")
        .unwrap_or_default()
        .trim()
        .to_string();

    if base_dir.is_empty() || ws_url.is_empty() {
        let active_file = home_dir().join(".cache/deepai-transport/active-account.json");
        if let Ok(raw) = fs::read_to_string(&active_file) {
            if let Ok(prof) = serde_json::from_str::<Value>(&raw) {
                if base_dir.is_empty() {
                    if let Some(bd) = prof.get("base_dir").and_then(|v| v.as_str()) {
                        if !bd.is_empty() {
                            base_dir = bd.to_string();
                        }
                    }
                }
                if ws_url.is_empty() {
                    if let Some(port) = prof.get("port").and_then(|v| v.as_u64()) {
                        ws_url = format!("ws://127.0.0.1:{port}/ws?orchestrationProtocol=2");
                    }
                }
            }
        }
    }

    if base_dir.is_empty() {
        base_dir = home_dir()
            .join(".deepai-code")
            .to_string_lossy()
            .into_owned();
    }
    if ws_url.is_empty() {
        ws_url = "ws://127.0.0.1:3773/ws?orchestrationProtocol=2".to_string();
    }
    (base_dir, ws_url)
}

async fn issue_session(deepai_bin: &str) -> Result<(String, Option<String>), String> {
    if let Ok(tok) = env::var("DEEPAI_WS_TOKEN") {
        if !tok.is_empty() {
            return Ok((tok, None));
        }
    }
    let (base_dir, _) = active_target();
    let output = Command::new(deepai_bin)
        .args([
            "auth",
            "session",
            "issue",
            "--base-dir",
            &base_dir,
            "--ttl",
            "24h",
            "--label",
            "deepai-acp",
            "--scope",
            "orchestration:read",
            "--scope",
            "orchestration:operate",
            "--json",
        ])
        .output()
        .await
        .map_err(|e| format!("Failed to run {deepai_bin}: {e}"))?;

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

async fn revoke_session(deepai_bin: &str, session_id: Option<&str>) {
    let Some(sid) = session_id else { return };
    let (base_dir, _) = active_target();
    let fut = Command::new(deepai_bin)
        .args(["auth", "session", "revoke", "--base-dir", &base_dir, sid])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    let _ = tokio::time::timeout(Duration::from_secs(3), fut).await;
}

fn extract_prompt_text(prompt_blocks: Option<&Value>) -> String {
    let Some(blocks) = prompt_blocks else {
        return String::new();
    };
    if let Some(s) = blocks.as_str() {
        return s.to_string();
    }
    let Some(arr) = blocks.as_array() else {
        return String::new();
    };
    let mut parts = Vec::new();
    for block in arr {
        let Some(obj) = block.as_object() else {
            continue;
        };
        let btype = obj.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if btype == "text" {
            if let Some(t) = obj.get("text").and_then(|v| v.as_str()) {
                parts.push(t.to_string());
            }
        } else if btype == "resource" {
            if let Some(res) = obj.get("resource").and_then(|v| v.as_object()) {
                if let Some(t) = res.get("text").and_then(|v| v.as_str()) {
                    let uri = res.get("uri").and_then(|v| v.as_str()).unwrap_or("");
                    if uri.is_empty() {
                        parts.push(t.to_string());
                    } else {
                        parts.push(format!("[{uri}]\n{t}"));
                    }
                }
            }
        }
    }
    parts.join("\n").trim().to_string()
}

fn normalize_model(model: Option<&str>, default_model: &str) -> String {
    let m = model.unwrap_or(default_model).trim();
    let m = if m.is_empty() { default_model.trim() } else { m };
    if m.contains('/') {
        m.to_string()
    } else {
        format!("deepai/{m}")
    }
}

fn canonical_path(path: &str) -> String {
    fs::canonicalize(path)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| path.to_string())
}

struct SessionState {
    thread_id: String,
    model: String,
    active_run_id: Option<String>,
    prompt_future: Option<oneshot::Sender<Result<String, String>>>,
    msg_offsets: HashMap<String, usize>,
    thought_offsets: HashMap<String, usize>,
    seen_tools: HashMap<String, String>,
    pending_requests: HashSet<String>,
    last_error: Option<String>,
}

struct WsConn {
    ws_tx: mpsc::UnboundedSender<String>,
    auth_session_id: Option<String>,
    recv_task: tokio::task::JoinHandle<()>,
}

struct DeepAIAcpBridge {
    deepai_bin: String,
    default_model: String,
    default_runtime_mode: String,
    ws_connect_lock: Mutex<()>,
    ws_conn: Mutex<Option<WsConn>>,
    rpc_waiters: Mutex<HashMap<String, oneshot::Sender<Value>>>,
    client_waiters: Mutex<HashMap<String, oneshot::Sender<Value>>>,
    sessions: Mutex<HashMap<String, Arc<Mutex<SessionState>>>>,
    sub_to_session: Mutex<HashMap<String, Arc<Mutex<SessionState>>>>,
    projects_by_root: Mutex<HashMap<String, String>>,
    stdout: Mutex<tokio::io::Stdout>,
    next_client_req_id: AtomicU64,
}

impl DeepAIAcpBridge {
    fn new() -> Arc<Self> {
        let deepai_bin = env_or("DEEPAI_BIN", || {
            home_dir()
                .join(".deepai-code/bin/deepai")
                .to_string_lossy()
                .into_owned()
        });
        let default_model = env_or("DEEPAI_ACP_MODEL", || {
            "deepai/nemotron-3.5-lightning-free".to_string()
        });
        let default_runtime_mode =
            env_or("DEEPAI_ACP_RUNTIME_MODE", || "full-access".to_string());

        Arc::new(Self {
            deepai_bin,
            default_model,
            default_runtime_mode,
            ws_connect_lock: Mutex::new(()),
            ws_conn: Mutex::new(None),
            rpc_waiters: Mutex::new(HashMap::new()),
            client_waiters: Mutex::new(HashMap::new()),
            sessions: Mutex::new(HashMap::new()),
            sub_to_session: Mutex::new(HashMap::new()),
            projects_by_root: Mutex::new(HashMap::new()),
            stdout: Mutex::new(tokio::io::stdout()),
            next_client_req_id: AtomicU64::new(1),
        })
    }

    async fn write_acp(&self, payload: &Value) {
        let Ok(mut line) = serde_json::to_string(payload) else {
            return;
        };
        line.push('\n');
        let mut out = self.stdout.lock().await;
        let _ = out.write_all(line.as_bytes()).await;
        let _ = out.flush().await;
    }

    async fn send_acp_result(&self, req_id: &Value, result: Value) {
        self.write_acp(&json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": result,
        }))
        .await;
    }

    async fn send_acp_error(&self, req_id: &Value, code: i64, message: &str) {
        self.write_acp(&json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "error": {"code": code, "message": message},
        }))
        .await;
    }

    async fn send_session_update(&self, session_id: &str, update: Value) {
        self.write_acp(&json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {"sessionId": session_id, "update": update},
        }))
        .await;
    }

    async fn request_acp_client(&self, method: &str, params: Value) -> Result<Value, String> {
        let n = self.next_client_req_id.fetch_add(1, Ordering::Relaxed);
        let req_id_str = format!("srv-{n}");
        let key = serde_json::to_string(&json!(req_id_str)).unwrap();
        let (tx, rx) = oneshot::channel();
        self.client_waiters.lock().await.insert(key.clone(), tx);

        self.write_acp(&json!({
            "jsonrpc": "2.0",
            "id": req_id_str,
            "method": method,
            "params": params,
        }))
        .await;

        rx.await
            .map_err(|_| "Client waiter dropped before response".to_string())
    }

    async fn ensure_ws(self: &Arc<Self>) -> Result<(), String> {
        if self.ws_conn.lock().await.is_some() {
            return Ok(());
        }
        let _guard = self.ws_connect_lock.lock().await;
        if self.ws_conn.lock().await.is_some() {
            return Ok(());
        }

        let (_, ws_url) = active_target();
        let (token, auth_session_id) = issue_session(&self.deepai_bin).await?;

        let mut req = ws_url
            .as_str()
            .into_client_request()
            .map_err(|e| format!("Invalid WS URL {ws_url}: {e}"))?;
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
                    revoke_session(&self.deepai_bin, auth_session_id.as_deref()).await;
                    return Err(format!("WS connect failed ({ws_url}): {e}"));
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

        let bridge = Arc::clone(self);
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
                                if let Some(tx) = bridge.rpc_waiters.lock().await.remove(rid_s) {
                                    let _ = tx.send(msg);
                                    continue;
                                }
                                if let Some(sess) =
                                    bridge.sub_to_session.lock().await.get(rid_s).cloned()
                                {
                                    let values = msg
                                        .get("values")
                                        .and_then(|v| v.as_array())
                                        .cloned()
                                        .unwrap_or_default();
                                    let b = Arc::clone(&bridge);
                                    tokio::spawn(async move {
                                        b.handle_thread_chunk(sess, values).await;
                                    });
                                }
                            }
                        } else if tag == "Exit" {
                            if let Some(ref rid_s) = rid {
                                if let Some(tx) = bridge.rpc_waiters.lock().await.remove(rid_s) {
                                    let _ = tx.send(msg);
                                }
                            }
                        } else if tag == "Defect" {
                            debug_log(&format!("WS Defect: {msg}"));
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
            debug_log(&format!("WS loop ended: {end_err}"));
            write_task.abort();
            let sessions: Vec<Arc<Mutex<SessionState>>> =
                bridge.sessions.lock().await.values().cloned().collect();
            for sess in sessions {
                let mut guard = sess.lock().await;
                if let Some(tx) = guard.prompt_future.take() {
                    let _ = tx.send(Err(format!("DeepAI WebSocket closed: {end_err}")));
                }
            }
            bridge.rpc_waiters.lock().await.clear();
            *bridge.ws_conn.lock().await = None;
        });

        *self.ws_conn.lock().await = Some(WsConn {
            ws_tx,
            auth_session_id,
            recv_task,
        });

        if let Err(e) = self.refresh_projects().await {
            self.close_ws().await;
            return Err(e);
        }
        Ok(())
    }

    async fn close_ws(&self) {
        let conn_opt = self.ws_conn.lock().await.take();
        if let Some(conn) = conn_opt {
            conn.recv_task.abort();
            drop(conn.ws_tx);
            revoke_session(&self.deepai_bin, conn.auth_session_id.as_deref()).await;
        }
    }

    async fn ws_send_raw(&self, payload: &Value) -> Result<(), String> {
        let guard = self.ws_conn.lock().await;
        let conn = guard
            .as_ref()
            .ok_or_else(|| "WebSocket not connected".to_string())?;
        conn.ws_tx
            .send(payload.to_string())
            .map_err(|_| "WebSocket send channel closed".to_string())
    }

    async fn ws_call(&self, tag: &str, payload: Value) -> Result<Value, String> {
        let req_id = Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        self.rpc_waiters.lock().await.insert(req_id.clone(), tx);

        let req = json!({
            "_tag": "Request",
            "id": req_id,
            "tag": tag,
            "payload": payload,
            "headers": [],
        });
        if let Err(e) = self.ws_send_raw(&req).await {
            self.rpc_waiters.lock().await.remove(&req_id);
            return Err(e);
        }

        rx.await
            .map_err(|_| format!("WS closed while waiting for {tag}"))
    }

    async fn refresh_projects(&self) -> Result<(), String> {
        let req_id = Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        self.rpc_waiters.lock().await.insert(req_id.clone(), tx);

        let req = json!({
            "_tag": "Request",
            "id": req_id,
            "tag": "orchestration.subscribeShell",
            "payload": {},
            "headers": [],
        });
        if let Err(e) = self.ws_send_raw(&req).await {
            self.rpc_waiters.lock().await.remove(&req_id);
            return Err(e);
        }

        let msg = match tokio::time::timeout(Duration::from_secs(10), rx).await {
            Ok(Ok(m)) => m,
            Ok(Err(_)) => return Err("WS closed during subscribeShell".to_string()),
            Err(_) => {
                self.rpc_waiters.lock().await.remove(&req_id);
                return Err("Timeout waiting for subscribeShell".to_string());
            }
        };

        if let Some(values) = msg.get("values").and_then(|v| v.as_array()) {
            let mut map = self.projects_by_root.lock().await;
            for v in values {
                if v.get("kind").and_then(|k| k.as_str()) == Some("snapshot") {
                    if let Some(projects) = v
                        .get("snapshot")
                        .and_then(|s| s.get("projects"))
                        .and_then(|p| p.as_array())
                    {
                        for p in projects {
                            let root = p.get("workspaceRoot").and_then(|r| r.as_str());
                            let pid = p.get("id").and_then(|i| i.as_str());
                            if let (Some(r), Some(id)) = (root, pid) {
                                map.insert(canonical_path(r), id.to_string());
                            }
                        }
                    }
                    break;
                }
            }
        }
        Ok(())
    }

    async fn ensure_project(&self, cwd: &str) -> Result<String, String> {
        let real = canonical_path(cwd);
        if let Some(pid) = self.projects_by_root.lock().await.get(&real).cloned() {
            return Ok(pid);
        }
        let pid = Uuid::new_v4().to_string();
        let title = PathBuf::from(&real)
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("workspace")
            .to_string();
        let res = self
            .ws_call(
                "orchestration.dispatchCommand",
                json!({
                    "type": "project.create",
                    "commandId": Uuid::new_v4().to_string(),
                    "projectId": pid,
                    "title": title,
                    "workspaceRoot": real,
                    "createWorkspaceRootIfMissing": false,
                }),
            )
            .await?;

        if res
            .get("exit")
            .and_then(|e| e.get("_tag"))
            .and_then(|t| t.as_str())
            != Some("Success")
        {
            return Err(format!("project.create failed: {res}"));
        }
        self.projects_by_root.lock().await.insert(real, pid.clone());
        Ok(pid)
    }

    async fn handle_thread_chunk(
        self: &Arc<Self>,
        sess_arc: Arc<Mutex<SessionState>>,
        values: Vec<Value>,
    ) {
        for v in values {
            if v.get("kind").and_then(|k| k.as_str()) != Some("event") {
                continue;
            }
            let Some(ev) = v.get("event") else { continue };
            let etype = ev.get("type").and_then(|t| t.as_str()).unwrap_or("");
            let pl = ev.get("payload").unwrap_or(&Value::Null);

            if etype == "message.updated"
                && pl.get("createdBy").and_then(|c| c.as_str()) == Some("agent")
            {
                let mid = pl.get("id").and_then(|i| i.as_str()).unwrap_or("").to_string();
                let text = pl.get("text").and_then(|t| t.as_str()).unwrap_or("");
                let (tid, delta_opt) = {
                    let mut sess = sess_arc.lock().await;
                    let prev = *sess.msg_offsets.get(&mid).unwrap_or(&0);
                    if text.len() > prev && text.is_char_boundary(prev) {
                        let d = text[prev..].to_string();
                        sess.msg_offsets.insert(mid, text.len());
                        (sess.thread_id.clone(), Some(d))
                    } else {
                        (sess.thread_id.clone(), None)
                    }
                };
                if let Some(delta) = delta_opt {
                    self.send_session_update(
                        &tid,
                        json!({
                            "sessionUpdate": "agent_message_chunk",
                            "content": {"type": "text", "text": delta},
                        }),
                    )
                    .await;
                }
            } else if etype == "turn-item.updated" {
                let itype = pl
                    .get("type")
                    .or_else(|| pl.get("kind"))
                    .and_then(|t| t.as_str())
                    .unwrap_or("");
                let iid = pl.get("id").and_then(|i| i.as_str()).unwrap_or("").to_string();

                if itype == "error" {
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
                        let err = match diag {
                            Some(d) if !d.is_empty() => format!("{m} ({d})"),
                            _ => m.to_string(),
                        };
                        sess_arc.lock().await.last_error = Some(err);
                    }
                } else if itype == "reasoning" || itype == "thinking" {
                    let text = pl.get("text").and_then(|t| t.as_str()).unwrap_or("");
                    let (tid, delta_opt) = {
                        let mut sess = sess_arc.lock().await;
                        let prev = *sess.thought_offsets.get(&iid).unwrap_or(&0);
                        if text.len() > prev && text.is_char_boundary(prev) {
                            let d = text[prev..].to_string();
                            sess.thought_offsets.insert(iid, text.len());
                            (sess.thread_id.clone(), Some(d))
                        } else {
                            (sess.thread_id.clone(), None)
                        }
                    };
                    if let Some(delta) = delta_opt {
                        self.send_session_update(
                            &tid,
                            json!({
                                "sessionUpdate": "agent_thought_chunk",
                                "content": {"type": "text", "text": delta},
                            }),
                        )
                        .await;
                    }
                } else if itype == "tool_call" {
                    let status = pl
                        .get("status")
                        .and_then(|s| s.as_str())
                        .unwrap_or("in_progress");
                    let title = pl
                        .get("toolName")
                        .or_else(|| pl.get("title"))
                        .or_else(|| pl.get("name"))
                        .and_then(|t| t.as_str())
                        .unwrap_or("tool");
                    let (tid, update_opt) = {
                        let mut sess = sess_arc.lock().await;
                        match sess.seen_tools.get(&iid).cloned() {
                            None => {
                                sess.seen_tools.insert(iid.clone(), status.to_string());
                                let mapped_status = if status == "running" {
                                    "in_progress"
                                } else {
                                    status
                                };
                                let raw_input = pl
                                    .get("input")
                                    .or_else(|| pl.get("arguments"))
                                    .cloned()
                                    .unwrap_or(Value::Null);
                                (
                                    sess.thread_id.clone(),
                                    Some(json!({
                                        "sessionUpdate": "tool_call",
                                        "toolCallId": iid,
                                        "title": title,
                                        "status": mapped_status,
                                        "rawInput": raw_input,
                                    })),
                                )
                            }
                            Some(prev_status) if prev_status != status => {
                                sess.seen_tools.insert(iid.clone(), status.to_string());
                                let mapped_status = if matches!(
                                    status,
                                    "done" | "completed" | "succeeded"
                                ) {
                                    "completed"
                                } else {
                                    status
                                };
                                let raw_output = pl
                                    .get("output")
                                    .or_else(|| pl.get("result"))
                                    .cloned()
                                    .unwrap_or(Value::Null);
                                (
                                    sess.thread_id.clone(),
                                    Some(json!({
                                        "sessionUpdate": "tool_call_update",
                                        "toolCallId": iid,
                                        "status": mapped_status,
                                        "rawOutput": raw_output,
                                    })),
                                )
                            }
                            _ => (sess.thread_id.clone(), None),
                        }
                    };
                    if let Some(upd) = update_opt {
                        self.send_session_update(&tid, upd).await;
                    }
                }
            } else if etype == "runtime-request.updated"
                && pl.get("status").and_then(|s| s.as_str()) == Some("pending")
            {
                let req_id = pl
                    .get("id")
                    .or_else(|| pl.get("requestId"))
                    .and_then(|r| r.as_str())
                    .map(ToString::to_string);
                if let Some(rid) = req_id {
                    let should_spawn = sess_arc.lock().await.pending_requests.insert(rid.clone());
                    if should_spawn {
                        let b = Arc::clone(self);
                        let s = Arc::clone(&sess_arc);
                        let pl_owned = pl.clone();
                        tokio::spawn(async move {
                            b.handle_permission_request(s, rid, pl_owned).await;
                        });
                    }
                }
            } else if etype == "run.updated" {
                let rid = pl.get("id").and_then(|r| r.as_str()).map(ToString::to_string);
                let status = pl.get("status").and_then(|s| s.as_str()).unwrap_or("");
                let mut sess = sess_arc.lock().await;
                if status == "running" {
                    if let Some(r) = rid {
                        sess.active_run_id = Some(r);
                    }
                } else if TERMINAL_RUN_STATUSES.contains(&status) {
                    if rid.is_some() && sess.active_run_id == rid {
                        sess.active_run_id = None;
                    }
                    if let Some(tx) = sess.prompt_future.take() {
                        if status == "failed" && sess.msg_offsets.is_empty() {
                            let err = sess.last_error.clone().unwrap_or_else(|| {
                                format!("DeepAI Code run failed ({})", sess.model)
                            });
                            let _ = tx.send(Err(err));
                        } else {
                            let stop = if status == "interrupted" || status == "cancelled" {
                                "cancelled"
                            } else {
                                "end_turn"
                            };
                            let _ = tx.send(Ok(stop.to_string()));
                        }
                    }
                }
            }
        }
    }

    async fn handle_permission_request(
        self: &Arc<Self>,
        sess_arc: Arc<Mutex<SessionState>>,
        req_id: String,
        pl: Value,
    ) {
        let thread_id = sess_arc.lock().await.thread_id.clone();
        let title = pl
            .get("prompt")
            .or_else(|| pl.get("title"))
            .or_else(|| pl.get("requestKind"))
            .and_then(|v| v.as_str())
            .unwrap_or("Tool execution");
        let raw_input = pl
            .get("detail")
            .or_else(|| pl.get("input"))
            .or_else(|| pl.get("args"))
            .cloned()
            .unwrap_or_else(|| pl.clone());

        let tool_call_info = json!({
            "toolCallId": req_id,
            "title": title,
            "kind": "execute",
            "status": "pending",
            "rawInput": raw_input,
        });
        let options = json!([
            {"optionId": "allow_once", "name": "Allow once", "kind": "allow_once"},
            {"optionId": "allow_always", "name": "Allow for session", "kind": "allow_always"},
            {"optionId": "reject_once", "name": "Reject", "kind": "reject_once"},
        ]);

        let decision = match self
            .request_acp_client(
                "session/request_permission",
                json!({
                    "sessionId": thread_id,
                    "toolCall": tool_call_info,
                    "options": options,
                }),
            )
            .await
        {
            Ok(resp) => {
                let outcome = resp
                    .get("result")
                    .and_then(|r| r.get("outcome"))
                    .unwrap_or(&Value::Null);
                if outcome.get("outcome").and_then(|o| o.as_str()) == Some("selected") {
                    match outcome.get("optionId").and_then(|o| o.as_str()) {
                        Some("allow_once") => "accept",
                        Some("allow_always") => "acceptForSession",
                        Some("reject_once") => "decline",
                        _ => "cancel",
                    }
                } else {
                    "cancel"
                }
            }
            Err(e) => {
                debug_log(&format!("Permission request failed: {e}"));
                "cancel"
            }
        };

        let _ = self
            .ws_call(
                "orchestration.dispatchCommand",
                json!({
                    "type": "runtime-request.respond",
                    "commandId": Uuid::new_v4().to_string(),
                    "threadId": thread_id,
                    "requestId": req_id,
                    "decision": decision,
                }),
            )
            .await;
    }

    async fn handle_acp_message(self: Arc<Self>, msg: Value) {
        if msg.get("method").is_none() {
            if let Some(id_val) = msg.get("id") {
                let key = serde_json::to_string(id_val).unwrap_or_default();
                if let Some(tx) = self.client_waiters.lock().await.remove(&key) {
                    let _ = tx.send(msg);
                }
                return;
            }
        }

        let method = msg
            .get("method")
            .and_then(|m| m.as_str())
            .unwrap_or("")
            .to_string();
        let req_id = msg.get("id").cloned();
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

        let res: Result<(), (i64, String)> = async {
            match method.as_str() {
                "initialize" => {
                    if let Some(ref id) = req_id {
                        self.send_acp_result(
                            id,
                            json!({
                                "protocolVersion": 1,
                                "agentCapabilities": {
                                    "loadSession": false,
                                    "promptCapabilities": {
                                        "image": false,
                                        "audio": false,
                                        "embeddedContext": true,
                                    },
                                },
                                "agentInfo": {
                                    "name": "deepai-acp",
                                    "title": "DeepAI Code (Pi) ACP",
                                    "version": "0.1.0",
                                },
                            }),
                        )
                        .await;
                    }
                    Ok(())
                }
                "authenticate" => {
                    self.ensure_ws().await.map_err(|e| (-32000, e))?;
                    if let Some(ref id) = req_id {
                        self.send_acp_result(id, json!({})).await;
                    }
                    Ok(())
                }
                "session/new" => {
                    self.ensure_ws().await.map_err(|e| (-32000, e))?;
                    let cwd = params
                        .get("cwd")
                        .and_then(|c| c.as_str())
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                        .unwrap_or_else(|| {
                            env::current_dir()
                                .map(|p| p.to_string_lossy().into_owned())
                                .unwrap_or_else(|_| ".".to_string())
                        });
                    let model = normalize_model(
                        params.get("model").and_then(|m| m.as_str()),
                        &self.default_model,
                    );
                    let project_id = self.ensure_project(&cwd).await.map_err(|e| (-32000, e))?;
                    let tid = Uuid::new_v4().to_string();
                    let title_suffix = PathBuf::from(&cwd)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .filter(|s| !s.is_empty())
                        .unwrap_or("session")
                        .to_string();

                    let launch_res = self
                        .ws_call(
                            "orchestration.launchThread",
                            json!({
                                "commandId": Uuid::new_v4().to_string(),
                                "threadId": tid,
                                "projectId": project_id,
                                "title": format!("ACP: {title_suffix}"),
                                "generateTitle": false,
                                "modelSelection": {"instanceId": "deepai", "model": model},
                                "runtimeMode": self.default_runtime_mode,
                                "interactionMode": "default",
                                "workspaceStrategy": {"type": "root"},
                            }),
                        )
                        .await
                        .map_err(|e| (-32000, e))?;

                    if launch_res
                        .get("exit")
                        .and_then(|e| e.get("_tag"))
                        .and_then(|t| t.as_str())
                        != Some("Success")
                    {
                        return Err((-32000, format!("launchThread failed: {launch_res}")));
                    }

                    let sub_req_id = Uuid::new_v4().to_string();
                    let sess = Arc::new(Mutex::new(SessionState {
                        thread_id: tid.clone(),
                        model,
                        active_run_id: None,
                        prompt_future: None,
                        msg_offsets: HashMap::new(),
                        thought_offsets: HashMap::new(),
                        seen_tools: HashMap::new(),
                        pending_requests: HashSet::new(),
                        last_error: None,
                    }));
                    self.sessions
                        .lock()
                        .await
                        .insert(tid.clone(), Arc::clone(&sess));
                    self.sub_to_session
                        .lock()
                        .await
                        .insert(sub_req_id.clone(), sess);

                    self.ws_send_raw(&json!({
                        "_tag": "Request",
                        "id": sub_req_id,
                        "tag": "orchestration.subscribeThread",
                        "payload": {"threadId": tid, "requestCompletionMarker": true},
                        "headers": [],
                    }))
                    .await
                    .map_err(|e| (-32000, e))?;

                    if let Some(ref id) = req_id {
                        self.send_acp_result(id, json!({"sessionId": tid})).await;
                    }
                    Ok(())
                }
                "session/prompt" => {
                    let sid = params
                        .get("sessionId")
                        .and_then(|s| s.as_str())
                        .unwrap_or("");
                    let sess_opt = self.sessions.lock().await.get(sid).cloned();
                    let Some(sess_arc) = sess_opt else {
                        return Err((-32602, format!("Unknown sessionId: {sid}")));
                    };

                    let text = extract_prompt_text(params.get("prompt"));
                    let (tx, rx) = oneshot::channel();
                    let thread_id = {
                        let mut sess = sess_arc.lock().await;
                        sess.prompt_future = Some(tx);
                        sess.thread_id.clone()
                    };

                    let dispatch_res = self
                        .ws_call(
                            "orchestration.dispatchCommand",
                            json!({
                                "type": "message.dispatch",
                                "createdBy": "user",
                                "creationSource": "web",
                                "commandId": Uuid::new_v4().to_string(),
                                "threadId": thread_id,
                                "messageId": Uuid::new_v4().to_string(),
                                "text": text,
                                "attachments": [],
                                "dispatchMode": {"type": "start_immediately"},
                            }),
                        )
                        .await
                        .map_err(|e| (-32000, e))?;

                    if dispatch_res
                        .get("exit")
                        .and_then(|e| e.get("_tag"))
                        .and_then(|t| t.as_str())
                        != Some("Success")
                    {
                        return Err((-32000, format!("message.dispatch failed: {dispatch_res}")));
                    }

                    let stop_reason = rx
                        .await
                        .map_err(|_| (-32000, "Prompt future cancelled".to_string()))?
                        .map_err(|e| (-32000, e))?;

                    if let Some(ref id) = req_id {
                        self.send_acp_result(id, json!({"stopReason": stop_reason}))
                            .await;
                    }
                    Ok(())
                }
                "session/cancel" => {
                    let sid = params
                        .get("sessionId")
                        .and_then(|s| s.as_str())
                        .unwrap_or("");
                    let sess_opt = self.sessions.lock().await.get(sid).cloned();
                    if let Some(sess_arc) = sess_opt {
                        let (thread_id, run_id_opt) = {
                            let sess = sess_arc.lock().await;
                            (sess.thread_id.clone(), sess.active_run_id.clone())
                        };
                        if let Some(run_id) = run_id_opt {
                            let _ = self
                                .ws_call(
                                    "orchestration.dispatchCommand",
                                    json!({
                                        "type": "run.interrupt",
                                        "commandId": Uuid::new_v4().to_string(),
                                        "threadId": thread_id,
                                        "runId": run_id,
                                        "reason": "ACP session/cancel",
                                    }),
                                )
                                .await;
                        }
                    }
                    Ok(())
                }
                _ => {
                    if req_id.is_some() {
                        Err((-32601, format!("Method not found: {method}")))
                    } else {
                        Ok(())
                    }
                }
            }
        }
        .await;

        if let Err((code, err_msg)) = res {
            if let Some(ref id) = req_id {
                self.send_acp_error(id, code, &err_msg).await;
            }
        }
    }
}

#[tokio::main]
async fn main() {
    let bridge = DeepAIAcpBridge::new();
    let stdin = BufReader::new(tokio::io::stdin());
    let mut lines = stdin.lines();

    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);

    loop {
        tokio::select! {
            _ = &mut ctrl_c => break,
            line_res = lines.next_line() => {
                match line_res {
                    Ok(Some(line)) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if let Ok(msg) = serde_json::from_str::<Value>(trimmed) {
                            let b = Arc::clone(&bridge);
                            tokio::spawn(async move {
                                b.handle_acp_message(msg).await;
                            });
                        }
                    }
                    Ok(None) | Err(_) => break,
                }
            }
        }
    }

    bridge.close_ws().await;
}
