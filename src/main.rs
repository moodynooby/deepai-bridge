//! deepai-bridge: direct OpenAI-compatible bridge to DeepAI upstream.
//!
//! Replaces the Python keyd/transport/proxy stack. No vendor app process:
//! per-account DAS1 apiKey authenticates directly against
//! https://api2.deepai.org/deepai_code/* with the lane header
//! `X-DeepAI-Code-Theos: <1..=10>` (426 lane_version_unsupported otherwise).

use deepai_bridge::accounts::{self, Account};
use deepai_bridge::{log, sse};
use anyhow::Result;
use chrono::Local;
use axum::{
    body::{Body, Bytes},
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Notify};

const UPSTREAM: &str = "https://api2.deepai.org";
const MAX_REQUEST_BYTES: usize = 32_000_000;
const UNAVAILABLE_MODELS: &[&str] = &["gpt-6.2-astra"];
const QUOTA_WORDS: &[&str] = &["theos", "rate limit", "too many requests", "daily limit", "quota", "try again at"];
const OVERLOAD_WORDS: &[&str] = &[
    "overload", "heavy load", "at capacity", "no capacity", "capacity exceeded",
    "servers are busy", "server is busy", "high demand", "temporarily unavailable", "try again later",
];

#[derive(Clone)]
struct Config {
    listen: String,
    upstream: String,
    lane: String,
    strict_tools: bool,
    accounts_dir: std::path::PathBuf,
    quota_min_secs: i64,
    overload_first_secs: i64,
    overload_repeat_secs: i64,
    state_file: std::path::PathBuf,
    pin_file: std::path::PathBuf,
    pin_account: String,
    queue_timeout_secs: i64,
    /// How long an (account, model) pair upstream called `model_not_found`
    /// stays skipped, so one account without the model's entitlement does not
    /// cost every request a failed attempt.
    model_deny_secs: i64,
    /// Model id tried when the requested model is unavailable on every account.
    /// Empty disables the fallback.
    fallback_model: String,
}

/// Per-account health mark, mirroring keyd quota/overload state.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct HealthRec {
    state: String, // quota | overload | error | ok
    until: i64,
    hits: u64,
    message: String,
    last_ok: i64,
}

impl Default for HealthRec {
    fn default() -> Self {
        HealthRec { state: "ok".into(), until: 0, hits: 0, message: String::new(), last_ok: 0 }
    }
}

struct AppState {
    cfg: Config,
    accounts: Vec<Account>,
    client: reqwest::Client,
    catalog: Mutex<Option<(Instant, Vec<Model>)>>,
    counter: AtomicUsize,
    health: StdMutex<HashMap<String, HealthRec>>,
    /// Accounts with one request currently in flight (upstream allows max 1).
    in_flight: StdMutex<HashSet<String>>,
    /// (account label, upstream model id) -> epoch until which that account is
    /// assumed to lack the model. Entitlement is per account, so this is not a
    /// health mark: the account keeps serving other models.
    model_deny: StdMutex<HashMap<(String, String), i64>>,
    slot_freed: Notify,
}

/// Holds an account's single in-flight slot; drop (including when a streamed
/// response body is dropped) releases it and wakes queued requests.
struct InFlightGuard {
    state: Arc<AppState>,
    label: String,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if let Ok(mut set) = self.state.in_flight.lock() {
            set.remove(&self.label);
        }
        self.state.slot_freed.notify_waiters();
    }
}

#[derive(Debug, Clone, Deserialize)]
struct Model {
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default, rename = "contextWindow")]
    context_window: Option<u64>,
}

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}

fn env_i64(key: &str, default: i64) -> i64 {
    std::env::var(key).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

impl Config {
    fn from_env() -> Self {
        let home = std::env::var("HOME").unwrap_or_default();
        let mut cfg = Config {
            listen: env_or("BRIDGE_ADDR", "127.0.0.1:8899"),
            upstream: env_or("DEEPAI_UPSTREAM", UPSTREAM),
            lane: env_or("DEEPAI_LANE", "10"),
            strict_tools: env_or("BRIDGE_STRICT_TOOLS", "0") == "1",
            accounts_dir: std::path::PathBuf::from(env_or(
                "DEEPAI_ACCOUNTS_DIR",
                &format!("{home}/.local/share/deepai-accounts"),
            )),
            quota_min_secs: env_i64("DEEPAI_QUOTA_MIN_SECONDS", 86400),
            overload_first_secs: env_i64("DEEPAI_OVERLOAD_FIRST_SECONDS", env_i64("DEEPAI_OVERLOAD_SECONDS", 43200)),
            overload_repeat_secs: env_i64("DEEPAI_OVERLOAD_REPEAT_SECONDS", 21600),
            state_file: std::path::PathBuf::from(env_or(
                "BRIDGE_STATE_FILE",
                &format!("{home}/.cache/deepai-transport/rust-bridge-state.json"),
            )),
            pin_file: std::path::PathBuf::from(env_or(
                "BRIDGE_PIN_FILE",
                &format!("{home}/.cache/deepai-transport/rust-bridge-pin.txt"),
            )),
            pin_account: String::new(),
            queue_timeout_secs: env_i64("DEEPAI_QUEUE_TIMEOUT_SECONDS", 300),
            model_deny_secs: env_i64("DEEPAI_MODEL_DENY_SECONDS", 3600),
            fallback_model: env_or("DEEPAI_FALLBACK_MODEL", "deepseek-v4.1-flash"),
        };
        let pin_file = cfg.pin_file.clone();
        if let Ok(s) = std::fs::read_to_string(&pin_file) {
            cfg.pin_account = s.trim().to_string();
        }
        cfg
    }
}

fn now_epoch() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Next local occurrence of a HH:MM[:SS] am/pm time named in `msg`
/// (keyd `_quota_reset`), else next local midnight + 60s.
fn quota_reset(msg: &str) -> i64 {
    use chrono::TimeZone;
    let now = Local::now();
    let fallback = now.date_naive().and_hms_opt(0, 0, 0).unwrap();
    let fallback = Local.from_local_datetime(&fallback).single().map(|d| (d + chrono::Duration::days(1)).timestamp() + 60).unwrap_or_else(|| now.timestamp() + 86400);
    let lower = msg.to_lowercase();
    for kw in ["try again at", "resets at", "reset at", "available at", "until"] {
        let Some(idx) = lower.find(kw) else { continue };
        let rest = lower[idx + kw.len()..].trim_start();
        fn parse_num<'a>(s: &'a str) -> Option<(i64, &'a str)> {
            let end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
            if end == 0 { return None; }
            Some((s[..end].parse().ok()?, &s[end..]))
        }
        let Some((mut hour, r)) = parse_num(rest) else { continue };
        let Some(r) = r.strip_prefix(':') else { continue };
        let Some((minute, r)) = parse_num(r) else { continue };
        let (sec, r) = if let Some(r2) = r.strip_prefix(':') {
            parse_num(r2).unwrap_or((0, ""))
        } else { (0, r) };
        let ampm = r.trim_start();
        if ampm.starts_with("pm") && hour < 12 { hour += 12; }
        if ampm.starts_with("am") && hour == 12 { hour = 0; }
        if (0..24).contains(&hour) && (0..60).contains(&minute) && (0..60).contains(&sec) {
            if let Some(mut t) = Local.from_local_datetime(&now.date_naive().and_hms_opt(hour as u32, minute as u32, sec as u32).unwrap()).single() {
                if t.timestamp() <= now.timestamp() { t += chrono::Duration::days(1); }
                return t.timestamp() + 5;
            }
        }
    }
    fallback
}

fn err_json(status: StatusCode, message: &str, ty: &str) -> Response {
    (status, Json(json!({"error": {"message": message, "type": ty}}))).into_response()
}

fn is_overload(status: StatusCode, body: &[u8]) -> bool {
    if status.as_u16() == 503 || status.as_u16() == 529 {
        return true;
    }
    let text = String::from_utf8_lossy(body).to_lowercase();
    OVERLOAD_WORDS.iter().any(|w| text.contains(w))
}

/// Per-account concurrency slot taken; another account likely has room.
/// Transient, unlike overload: fail over without marking the account.
fn is_session_busy(status: StatusCode, body: &[u8]) -> bool {
    status.as_u16() == 409
        && String::from_utf8_lossy(body)
            .to_lowercase()
            .contains("session_busy")
}

fn is_quota(status: StatusCode, body: &[u8]) -> bool {
    if status.as_u16() != 403 && status.as_u16() != 429 {
        return false;
    }
    let text = String::from_utf8_lossy(body).to_lowercase();
    QUOTA_WORDS.iter().any(|w| text.contains(w))
}

/// This account has no entitlement for the model (upstream answers 400
/// model_not_found). Per account, not per bridge: fail over, do not mark.
fn is_model_missing(status: StatusCode, body: &[u8]) -> bool {
    if status.as_u16() != 400 {
        return false;
    }
    let text = String::from_utf8_lossy(body).to_lowercase();
    text.contains("model_not_found") || text.contains("is not available on this endpoint")
}

/// Strip the external `deepai/` model prefix; bare upstream ids pass through.
fn upstream_model(model: &str) -> &str {
    model.strip_prefix("deepai/").unwrap_or(model)
}

impl AppState {
    fn upstream_req(&self, account: &Account, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        self.client
            .request(method, format!("{}{path}", self.cfg.upstream))
            .header("api-key", account.api_key())
            .header("X-DeepAI-Code-Theos", &self.cfg.lane)
            .header("Content-Type", "application/json")
    }

    /// Returns `(models, stale)`; `stale` means upstream failed and the
    /// cached copy was served instead.
    async fn catalog(&self) -> Result<(Vec<Model>, bool)> {
        {
            let guard = self.catalog.lock().await;
            if let Some((at, models)) = &*guard {
                if at.elapsed() < Duration::from_secs(300) {
                    return Ok((models.clone(), false));
                }
            }
        }
        let mut last_err = None;
        for acc in &self.accounts {
            match self.upstream_req(acc, reqwest::Method::GET, "/deepai_code/models").send().await {
                Ok(resp) if resp.status().is_success() => {
                    let v: Value = resp.json().await?;
                    let models: Vec<Model> = v
                        .get("models")
                        .and_then(|m| serde_json::from_value(m.clone()).ok())
                        .unwrap_or_default();
                    *self.catalog.lock().await = Some((Instant::now(), models.clone()));
                    return Ok((models, false));
                }
                Ok(resp) => {
                    let st = resp.status();
                    let txt = resp.text().await.unwrap_or_default();
                    last_err = Some(format!("catalog HTTP {st}: {}", &txt[..txt.len().min(200)]));
                }
                Err(e) => last_err = Some(format!("catalog error: {e}")),
            }
        }
        // Stale cache beats failure.
        if let Some((_, models)) = &*self.catalog.lock().await {
            return Ok((models.clone(), true));
        }
        Err(anyhow::anyhow!("{}", last_err.unwrap_or_else(|| "no accounts".into())))
    }

    fn save_health(&self, map: &HashMap<String, HealthRec>) {
        let path = &self.cfg.state_file;
        if let Some(parent) = path.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                log::warn("state_write", &format!("{}: {e}", parent.display()));
            }
        }
        if let Ok(s) = serde_json::to_string(map) {
            let tmp = path.with_extension("json.tmp");
            match std::fs::write(&tmp, s) {
                Ok(()) => {
                    if let Err(e) = std::fs::rename(&tmp, path) {
                        log::warn("state_write", &format!("{}: {e}", path.display()));
                    }
                }
                Err(e) => log::warn("state_write", &format!("{}: {e}", tmp.display())),
            }
        }
    }

    fn mark(&self, label: &str, rec: HealthRec) {
        let mut map = self.health.lock().unwrap();
        map.insert(label.to_string(), rec);
        self.save_health(&map);
    }

    fn mark_quota(&self, label: &str, msg: &str) {
        let now = now_epoch();
        let until = quota_reset(msg).max(now + self.cfg.quota_min_secs);
        let (hits, last_ok) = self.health.lock().unwrap().get(label).map(|r| (r.hits + 1, r.last_ok)).unwrap_or((1, 0));
        eprintln!("[health] quota account={label} until={until}");
        self.mark(label, HealthRec { state: "quota".into(), until, hits, message: msg.chars().take(300).collect(), last_ok });
    }

    fn mark_overload(&self, label: &str, msg: &str) {
        let now = now_epoch();
        let (hits, last_ok) = self.health.lock().unwrap().get(label).map(|r| (r.hits + 1, r.last_ok)).unwrap_or((1, 0));
        let cooldown = if hits <= 1 { self.cfg.overload_first_secs } else { self.cfg.overload_repeat_secs };
        eprintln!("[health] overload account={label} hits={hits} cooldown={cooldown}s");
        self.mark(label, HealthRec { state: "overload".into(), until: now + cooldown, hits, message: msg.chars().take(300).collect(), last_ok });
    }

    fn mark_error(&self, label: &str, msg: &str) {
        let now = now_epoch();
        let (hits, last_ok) = self.health.lock().unwrap().get(label).map(|r| (r.hits, r.last_ok)).unwrap_or((0, 0));
        self.mark(label, HealthRec { state: "error".into(), until: now + 300, hits, message: msg.chars().take(300).collect(), last_ok });
    }

    fn clear_on_success(&self, label: &str) {
        let did = {
            let mut map = self.health.lock().unwrap();
            match map.get_mut(label) {
                Some(r) => {
                    let changed = r.state != "ok" || r.until != 0 || r.hits != 0;
                    r.state = "ok".into();
                    r.until = 0;
                    r.hits = 0;
                    r.message.clear();
                    r.last_ok = now_epoch();
                    changed
                }
                None => {
                    map.insert(label.to_string(), HealthRec { last_ok: now_epoch(), ..Default::default() });
                    true
                }
            }
        };
        if did {
            let map = self.health.lock().unwrap();
            self.save_health(&map);
        }
    }

    fn marked_active(&self, label: &str) -> bool {
        let now = now_epoch();
        self.health.lock().unwrap().get(label)
            .map(|r| (r.state == "quota" || r.state == "overload") && r.until > now)
            .unwrap_or(false)
    }

    fn model_denied(&self, label: &str, model: &str) -> bool {
        let now = now_epoch();
        let mut map = self.model_deny.lock().unwrap();
        let key = (label.to_string(), model.to_string());
        match map.get(&key) {
            Some(&until) if until > now => true,
            Some(_) => {
                map.remove(&key);
                false
            }
            None => false,
        }
    }

    fn mark_model_missing(&self, label: &str, model: &str) {
        let until = now_epoch() + self.cfg.model_deny_secs;
        eprintln!("[health] model_not_found account={label} model={model} skip_until={until}");
        self.model_deny.lock().unwrap().insert((label.to_string(), model.to_string()), until);
    }

    fn account_order(&self) -> Vec<&Account> {
        if self.accounts.is_empty() {
            return Vec::new();
        }
        let start = self.counter.fetch_add(1, Ordering::Relaxed) % self.accounts.len();
        let rotated: Vec<&Account> = self.accounts.iter().cycle().skip(start).take(self.accounts.len()).collect();
        let (mut healthy, marked): (Vec<&Account>, Vec<&Account>) =
            rotated.into_iter().partition(|a| !self.marked_active(&a.label));
        // Free accounts first, pin first among equals; busy accounts wait.
        let busy = self.in_flight.lock().unwrap().clone();
        let pin = &self.cfg.pin_account;
        healthy.sort_by_key(|a| {
            let is_pin = !pin.is_empty() && a.label == *pin;
            (busy.contains(&a.label) as u8, if is_pin { 0 } else { 1 })
        });
        if healthy.is_empty() { marked } else { [healthy, marked].concat() }
    }

    fn try_acquire(self: &Arc<Self>, label: &str) -> Option<InFlightGuard> {
        if !self.in_flight.lock().unwrap().insert(label.to_string()) {
            return None;
        }
        Some(InFlightGuard { state: Arc::clone(self), label: label.to_string() })
    }

    fn in_flight(&self, label: &str) -> bool {
        self.in_flight.lock().unwrap().contains(label)
    }

    /// Wait until a healthy account is free (not in flight and not in this
    /// request's session_busy cooldown), or until `deadline`.
    async fn wait_for_slot(&self, deadline: Instant, blocked: &HashMap<String, Instant>, model: &str) {
        let notified = self.slot_freed.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let now = Instant::now();
        let ready = {
            let in_flight = self.in_flight.lock().unwrap().clone();
            self.accounts.iter().any(|a| {
                !self.marked_active(&a.label)
                    && !self.model_denied(&a.label, model)
                    && !in_flight.contains(&a.label)
                    && !blocked.get(&a.label).is_some_and(|t| *t > now)
            })
        };
        if ready {
            return;
        }
        tokio::select! {
            _ = &mut notified => {}
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {}
        }
    }
}

fn iso(ts: i64) -> String {
    if ts <= 0 {
        return String::new();
    }
    chrono::DateTime::from_timestamp(ts, 0)
        .map(|d| d.with_timezone(&chrono::Local).to_rfc3339())
        .unwrap_or_default()
}

async fn health(State(st): State<Arc<AppState>>) -> impl IntoResponse {
    let models = st.catalog().await.map(|(m, _)| m.len()).unwrap_or(0);
    let now = now_epoch();
    let detail: Vec<Value> = {
        let map = st.health.lock().unwrap();
        st.accounts
            .iter()
            .map(|a| {
                let r = map.get(&a.label);
                let (state, until, hits, message, last_ok) = match r {
                    Some(r) => (
                        if (r.state == "quota" || r.state == "overload" || r.state == "error") && r.until > now {
                            r.state.clone()
                        } else {
                            "ok".to_string()
                        },
                        if r.until > now { r.until } else { 0 },
                        r.hits,
                        r.message.clone(),
                        r.last_ok,
                    ),
                    None => ("ok".to_string(), 0, 0, String::new(), 0),
                };
                json!({
                    "label": a.label,
                    "username": a.username,
                    "state": state,
                    "until": iso(until),
                    "until_epoch": until,
                    "strikes": hits,
                    "last_error": message,
                    "last_ok": iso(last_ok),
                    "in_flight": st.in_flight(&a.label),
                })
            })
            .collect()
    };
    Json(json!({
        "ok": detail.iter().any(|d| d.get("state").and_then(|v| v.as_str()) == Some("ok")) || st.accounts.is_empty(),
        "accounts": st.accounts.len(),
        "models": models,
        "lane": st.cfg.lane,
        "strict_tools": st.cfg.strict_tools,
        "pin": st.cfg.pin_account,
        "account_detail": detail,
    }))
}

async fn list_models(State(st): State<Arc<AppState>>) -> Response {
    let mut lg = log::ReqLog::new("models");
    let resp = match st.catalog().await {
        Ok((models, stale)) => {
            if stale {
                lg.set("catalog_stale", true);
            }
            let data: Vec<Value> = models
                .iter()
                .filter(|m| !UNAVAILABLE_MODELS.contains(&m.id.as_str()))
                .map(|m| {
                    json!({
                        "id": m.id,
                        "object": "model",
                        "created": 0,
                        "owned_by": "deepai",
                        "name": m.name.clone().unwrap_or_else(|| m.id.clone()),
                        "context_length": m.context_window.unwrap_or(200_000),
                    })
                })
                .collect();
            (StatusCode::OK, Json(json!({"object": "list", "data": data}))).into_response()
        }
        Err(e) => {
            lg.set_error(&format!("catalog unavailable: {e}"));
            err_json(StatusCode::BAD_GATEWAY, &format!("catalog unavailable: {e}"), "deepai_transport_error")
        }
    };
    lg.done(resp)
}

async fn get_model(State(st): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    let mut lg = log::ReqLog::new("model");
    lg.set("model", id.clone());
    let resp = match st.catalog().await {
        Ok((models, stale)) => {
            if stale {
                lg.set("catalog_stale", true);
            }
            match models.iter().find(|m| m.id == upstream_model(&id)) {
            Some(m) => Json(json!({
                "id": m.id, "object": "model", "created": 0, "owned_by": "deepai",
                "name": m.name.clone().unwrap_or_else(|| m.id.clone()),
                "context_length": m.context_window.unwrap_or(200_000),
            }))
            .into_response(),
            None => {
                lg.set_error(&format!("model {id} not found"));
                err_json(StatusCode::NOT_FOUND, &format!("model {id} not found"), "model_not_found")
            }
            }
        },
        Err(e) => {
            lg.set_error(&format!("catalog unavailable: {e}"));
            err_json(StatusCode::BAD_GATEWAY, &format!("catalog unavailable: {e}"), "deepai_transport_error")
        }
    };
    lg.done(resp)
}

fn passthrough(status: StatusCode, content_type: &str, body: Bytes) -> Response {
    let mut resp = Response::new(Body::from(body));
    *resp.status_mut() = status;
    resp.headers_mut()
        .insert(axum::http::header::CONTENT_TYPE, content_type.parse().unwrap_or("application/json".parse().unwrap()));
    resp.headers_mut().insert(axum::http::header::CACHE_CONTROL, "no-store".parse().unwrap());
    resp
}

async fn chat(State(st): State<Arc<AppState>>, headers: HeaderMap, body: Bytes) -> Response {
    let mut lg = log::ReqLog::new("chat");
    lg.set("bytes_in", body.len() as u64);
    lg.set_input(&body);
    if body.len() > MAX_REQUEST_BYTES {
        lg.set_error("context_length_exceeded");
        return lg.done(
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {
                    "message": "This conversation exceeds the context window. Compact it to continue.",
                    "type": "context_length_exceeded", "code": "context_length_exceeded"}})),
            )
                .into_response(),
        );
    }
    let mut payload: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            lg.set_error(&format!("invalid JSON body: {e}"));
            return lg.done(err_json(StatusCode::BAD_REQUEST, "invalid JSON body", "invalid_request_error"));
        }
    };
    let stream = payload.get("stream").and_then(|v| v.as_bool()).unwrap_or(false);
    let model_in = payload.get("model").and_then(|v| v.as_str()).unwrap_or("").to_string();
    lg.set("model", model_in.clone());
    lg.set("stream", stream);
    lg.inspect_request(&payload);
    let mut up_model = upstream_model(&model_in).to_string();
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("model".into(), json!(up_model));
    }
    let has_tools = payload.get("tools").and_then(|t| t.as_array()).is_some_and(|a| !a.is_empty());

    if st.accounts.is_empty() {
        if st.cfg.strict_tools && has_tools {
            lg.set_error("deepai_tool_key_unavailable");
            return lg.done(err_json(
                StatusCode::SERVICE_UNAVAILABLE,
                &format!("no tool-capable DeepAI key for model {model_in} (all accounts are quota-blocked or unavailable)"),
                "deepai_tool_key_unavailable",
            ));
        }
        lg.set_error("no accounts");
        return lg.done(err_json(StatusCode::SERVICE_UNAVAILABLE, "DeepAI Code transport unavailable (no accounts)", "deepai_transport_error"));
    }

    let mut req_body = serde_json::to_vec(&payload).unwrap_or_else(|_| body.to_vec());
    let queue_timeout = Duration::from_secs(st.cfg.queue_timeout_secs.max(0) as u64);
    let deadline = Instant::now() + queue_timeout;
    let can_queue = !queue_timeout.is_zero();
    let mut last: Option<(StatusCode, String, Bytes)> = None;
    let mut last_err = String::new();
    let mut attempted: HashSet<String> = HashSet::new();
    let mut skipped_logged: HashSet<String> = HashSet::new();
    let mut all_marked_logged = false;
    let mut queued = false;
    let mut queue_timed_out = false;
    let mut saw_busy = false;
    let mut busy_until: HashMap<String, Instant> = HashMap::new();
    let mut saw_model_missing = false;
    let mut saw_other_failure = false;
    let mut fallback_tried = false;

    'requests: loop {
    loop {
        let order = st.account_order();
        if !all_marked_logged && !order.is_empty() && order.iter().all(|a| st.marked_active(&a.label)) {
            lg.set("all_marked", true);
            all_marked_logged = true;
        }
        let mut any_busy = false;

        for acc in order {
            // Skip accounts currently marked quota/overload (dead for now).
            if st.marked_active(&acc.label) {
                if !attempted.contains(&acc.label) && skipped_logged.insert(acc.label.clone()) {
                    lg.attempt_skipped(&acc.label);
                }
                continue;
            }
            // This account previously answered model_not_found for this model.
            if st.model_denied(&acc.label, &up_model) {
                saw_model_missing = true;
                if !attempted.contains(&acc.label) && skipped_logged.insert(format!("{}+model", acc.label)) {
                    lg.attempt(&acc.label, 0, "skipped_model_missing", 0, None);
                }
                continue;
            }
            // Upstream answered session_busy for this account: back off briefly.
            if busy_until.get(&acc.label).is_some_and(|t| *t > Instant::now()) {
                any_busy = true;
                continue;
            }
            // Upstream allows one in-flight request per account; wait for a free account.
            let Some(guard) = st.try_acquire(&acc.label) else {
                any_busy = true;
                continue;
            };
            attempted.insert(acc.label.clone());
            let req = st.upstream_req(acc, reqwest::Method::POST, "/deepai_code/chat/completions").body(req_body.clone());
            let _ = &headers; // client Authorization is local-only; upstream uses api-key
            let t0 = Instant::now();
            let resp = match req.send().await {
                Ok(r) => r,
                Err(e) => {
                    last_err = format!("upstream error: {e}");
                    lg.attempt(&acc.label, 0, "transport_error", ms(t0), Some(&last_err));
                    saw_other_failure = true;
                    continue;
                }
            };
            let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            let ctype = resp
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("application/json")
                .to_string();

            if !status.is_success() {
                let data = resp.bytes().await.unwrap_or_default();
                let msg = String::from_utf8_lossy(&data).into_owned();
                if is_quota(status, &data) {
                    lg.attempt(&acc.label, status.as_u16(), "quota", ms(t0), Some(&msg));
                    st.mark_quota(&acc.label, &msg);
                    last = Some((status, ctype, data));
                    saw_other_failure = true;
                    continue;
                }
                if is_overload(status, &data) {
                    lg.attempt(&acc.label, status.as_u16(), "overload", ms(t0), Some(&msg));
                    st.mark_overload(&acc.label, &msg);
                    last = Some((status, ctype, data));
                    saw_other_failure = true;
                    continue;
                }
                if is_session_busy(status, &data) {
                    lg.attempt(&acc.label, status.as_u16(), "session_busy", ms(t0), Some(&msg));
                    last = Some((status, ctype, data));
                    busy_until.insert(acc.label.clone(), Instant::now() + Duration::from_secs(1));
                    saw_other_failure = true;
                    any_busy = true;
                    continue;
                }
                if is_model_missing(status, &data) {
                    lg.attempt(&acc.label, status.as_u16(), "model_missing", ms(t0), Some(&msg));
                    st.mark_model_missing(&acc.label, &up_model);
                    saw_model_missing = true;
                    last = Some((status, ctype, data));
                    continue;
                }
                if status.is_server_error() {
                    st.mark_error(&acc.label, &msg);
                }
                let class = if log::context_error(&msg) { "context" } else { "passthrough" };
                lg.attempt(&acc.label, status.as_u16(), class, ms(t0), Some(&msg));
                lg.set_error(&msg);
                return lg.done(passthrough(status, &ctype, data));
            }
            st.clear_on_success(&acc.label);
            lg.attempt(&acc.label, status.as_u16(), "ok", ms(t0), None);

            if stream && ctype.contains("text/event-stream") {
                let s = resp.bytes_stream().map(|r| r.map_err(|e| std::io::Error::other(e.to_string())));
                let tap = log::tap_stream(s, lg.id(), model_in.clone(), lg.tools_offered());
                // Keep the account slot held until the response body is dropped.
                let tap = tap.map(move |item| {
                    let _ = &guard;
                    item
                });
                let mut out = Response::new(Body::from_stream(tap));
                *out.status_mut() = status;
                out.headers_mut().insert(axum::http::header::CONTENT_TYPE, ctype.parse().unwrap_or("text/event-stream".parse().unwrap()));
                out.headers_mut().insert(axum::http::header::CACHE_CONTROL, "no-cache".parse().unwrap());
                return lg.done(out);
            }

            let data = resp.bytes().await.unwrap_or_default();
            if !stream && ctype.contains("text/event-stream") {
                let agg = sse::aggregate(&data);
                lg.completion(&agg);
                return lg.done(passthrough(StatusCode::OK, "application/json", Bytes::from(agg)));
            }
            lg.completion(&data);
            return lg.done(passthrough(status, &ctype, data));
        }

        saw_busy |= any_busy;
        if !any_busy || !can_queue {
            break;
        }
        if Instant::now() >= deadline {
            queue_timed_out = true;
            break;
        }
        if !queued {
            queued = true;
            lg.set("queued", true);
        }
        let next_probe = busy_until
            .values()
            .filter(|t| **t > Instant::now())
            .min()
            .copied()
            .unwrap_or(deadline);
        st.wait_for_slot(next_probe.min(deadline), &busy_until, &up_model).await;
    }

    if (queue_timed_out || (!can_queue && saw_busy)) && last.is_none() && last_err.is_empty() {
        let msg = "all accounts busy (one in-flight request per account); retry shortly";
        lg.set_error(msg);
        return lg.done(err_json(StatusCode::CONFLICT, msg, "session_busy"));
    }
    let fb = st.cfg.fallback_model.trim();
    let model_missing_only = saw_model_missing
        && !saw_other_failure
        && match &last {
            Some((s, _, d)) => is_model_missing(*s, d),
            None => last_err.is_empty(),
        };
    if !fallback_tried && model_missing_only && !fb.is_empty() && fb != up_model {
        fallback_tried = true;
        eprintln!("[fallback] requested={up_model} fallback={fb}");
        lg.set("fallback_model", fb.to_string());
        up_model = fb.to_string();
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("model".into(), json!(up_model));
        }
        req_body = serde_json::to_vec(&payload).unwrap_or_else(|_| body.to_vec());
        last = None;
        last_err.clear();
        attempted.clear();
        skipped_logged.clear();
        busy_until.clear();
        saw_busy = false;
        saw_other_failure = false;
        queue_timed_out = false;
        continue 'requests;
    }
    if let Some((status, ctype, data)) = last {
        lg.set_error(&format!("all accounts failed; last {status}"));
        return lg.done(passthrough(status, &ctype, data));
    }
    if model_missing_only && last_err.is_empty() {
        let msg = format!("Model '{}' is not available on any account", model_in);
        lg.set_error(&msg);
        return lg.done(err_json(StatusCode::BAD_REQUEST, &msg, "model_not_found"));
    }
    let msg = if last_err.is_empty() { "DeepAI Code transport unavailable".to_string() } else { last_err };
    lg.set_error(&msg);
    return lg.done(err_json(StatusCode::BAD_GATEWAY, &msg, "deepai_transport_error"));
    }
}

fn ms(t: Instant) -> u64 {
    t.elapsed().as_millis().min(u64::MAX as u128) as u64
}

/// Catches requests that never reach a handler (body/extractor rejections):
/// those responses carry no `log::Logged` marker.
async fn http_log(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let resp = next.run(req).await;
    if resp.status().as_u16() >= 400 && resp.extensions().get::<log::Logged>().is_none() {
        let mut lg = log::ReqLog::new("unhandled");
        lg.set("path", path);
        lg.set("method", method.as_str().to_string());
        lg.set_error("rejected before handler");
        return lg.done(resp);
    }
    resp
}

async fn not_found(uri: axum::http::Uri) -> Response {
    let mut lg = log::ReqLog::new("not_found");
    lg.set("path", uri.path().to_string());
    lg.set_error("unsupported path");
    lg.done(err_json(StatusCode::NOT_FOUND, "unsupported path", "deepai_transport_error"))
}

#[tokio::main]
async fn main() -> Result<()> {
    let cfg = Config::from_env();
    // Before accounts load so secret/read failures reach the journal.
    match log::init_from_env(&cfg.listen) {
        Some((path, bodies)) => eprintln!("[bridge] log={path} bodies={bodies}"),
        None => eprintln!("[bridge] log=disabled"),
    }
    let home = std::path::PathBuf::from(env_or("HOME", ""));
    let accounts = accounts::load_all(&cfg.accounts_dir, &home);
    eprintln!(
        "[bridge] accounts={} lane={} strict_tools={} listen={}",
        accounts.len(), cfg.lane, cfg.strict_tools, cfg.listen
    );

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(900))
        .build()?;
    let loaded_health: HashMap<String, HealthRec> = cfg
        .state_file
        .exists()
        .then(|| std::fs::read_to_string(&cfg.state_file).ok())
        .flatten()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let state = Arc::new(AppState {
        cfg,
        accounts,
        client,
        catalog: Mutex::new(None),
        counter: AtomicUsize::new(0),
        health: StdMutex::new(loaded_health),
        in_flight: StdMutex::new(HashSet::new()),
        model_deny: StdMutex::new(HashMap::new()),
        slot_freed: Notify::new(),
    });

    let app = Router::new()
        .route("/health", get(health))
        .route("/v1/health", get(health))
        .route("/v1/models", get(list_models))
        .route("/models", get(list_models))
        .route("/v1/models/{id}", get(get_model))
        .route("/v1/chat/completions", post(chat))
        .layer(axum::extract::DefaultBodyLimit::disable())
        .layer(axum::middleware::from_fn(http_log))
        .fallback(not_found)
        .with_state(state.clone());

    let listener = tokio::net::TcpListener::bind(&state.cfg.listen).await?;
    eprintln!("[bridge] listening on {}", state.cfg.listen);
    axum::serve(listener, app).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_not_found_is_per_account_failure() {
        let body = br#"{"error": {"message": "Model 'deepseek-v4.1-flash-1214' is not available on this endpoint.", "type": "model_not_found", "code": "model_not_found"}}"#;
        assert!(is_model_missing(StatusCode::BAD_REQUEST, body));
        assert!(!is_model_missing(StatusCode::NOT_FOUND, body));
        assert!(!is_model_missing(StatusCode::BAD_REQUEST, br#"{"error":{"message":"bad request"}}"#));
    }
}
