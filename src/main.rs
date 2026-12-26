use axum::{
    extract::Path as AxumPath,
    http::StatusCode,
    response::Html,
    routing::{delete, get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

const DEFAULT_UI_PORT: u16 = 8898;
const INDEX_HTML: &str = include_str!("control_ui.html");

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ActiveProfile {
    label: String,
    base_dir: String,
    port: u16,
}

#[derive(Clone, Debug, Serialize)]
struct ProfileEntry {
    label: String,
    base_dir: String,
    port: u16,
    port_live: bool,
    model_count: usize,
}

#[derive(Clone, Debug, Default, Serialize)]
struct AccountInfo {
    signed_in: bool,
    username: String,
    account_id: String,
    is_pro: bool,
    plan: String,
    balance: String,
    granted: String,
    refresh_at: String,
    allowance_enabled: bool,
    allowance_stale: bool,
    cloud_sync: bool,
    analytics: bool,
    history_pending: u64,
    history_quarantined: u64,
    history_warning: String,
    health_state: String,
    health_until: String,
    health_strikes: u64,
    in_flight: bool,
    ws_connected: bool,
    last_ok: u64,
    last_error: String,
}

#[derive(Clone, Debug, Default, Serialize)]
struct BridgeHealth {
    service_active: bool,
    http_ok: bool,
    ws_connected: bool,
    models_count: usize,
    mode: String,
    strict_tools: bool,
    error: String,
    accounts_by_label: HashMap<String, AccountInfo>,
}

#[derive(Clone, Debug, Serialize)]
struct ControlState {
    active: ActiveProfile,
    pinned: bool,
    health: BridgeHealth,
    profiles: Vec<ProfileEntry>,
}

#[derive(Clone, Debug, Serialize)]
struct ActionResponse {
    message: String,
    state: ControlState,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ThreadEntry {
    thread_id: String,
    title: String,
    model: String,
    created_at: String,
    updated_at: String,
    deleted_at: Option<String>,
    msg_count: u64,
}

#[derive(Deserialize)]
struct CreateProfileReq {
    name: String,
}

fn home_dir() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/tmp".into()))
}

fn active_file(home: &Path) -> PathBuf {
    home.join(".cache/deepai-transport/active-account.json")
}

fn accounts_root(home: &Path) -> PathBuf {
    home.join(".local/share/deepai-accounts")
}

fn deepai_bin(home: &Path) -> PathBuf {
    home.join(".deepai-code/bin/deepai")
}

fn load_state(home: &Path) -> ControlState {
    let default_dir = home.join(".deepai-code");

    let parsed_active = fs::read_to_string(active_file(home))
        .ok()
        .and_then(|raw| serde_json::from_str::<ActiveProfile>(&raw).ok());
    let pinned = parsed_active.is_some();
    let active = parsed_active.unwrap_or_else(|| ActiveProfile {
        label: "default".into(),
        base_dir: default_dir.to_string_lossy().to_string(),
        port: 3773,
    });

    let mut profiles = vec![ProfileEntry {
        label: "default".into(),
        base_dir: default_dir.to_string_lossy().to_string(),
        port: 3773,
        port_live: tcp_alive(3773),
        model_count: count_models(&default_dir),
    }];

    let mut next_port: u16 = 3774;
    if let Ok(entries) = fs::read_dir(accounts_root(home)) {
        let mut dirs: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|x| x.path()))
            .filter(|p| p.is_dir())
            .collect();
        dirs.sort();
        for dir in dirs {
            let label = dir
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("account")
                .to_string();
            let port = read_profile_port(&dir).unwrap_or_else(|| {
                let p = next_port;
                next_port += 1;
                p
            });
            if port >= next_port {
                next_port = port + 1;
            }
            profiles.push(ProfileEntry {
                label,
                base_dir: dir.to_string_lossy().to_string(),
                port,
                port_live: tcp_alive(port),
                model_count: count_models(&dir),
            });
        }
    }

    ControlState {
        active,
        pinned,
        health: probe_bridge(),
        profiles,
    }
}

fn find_profile(home: &Path, label: &str) -> Option<ProfileEntry> {
    load_state(home)
        .profiles
        .into_iter()
        .find(|p| p.label == label)
}

fn set_active(home: &Path, prof: &ProfileEntry) -> Result<String, String> {
    let active = ActiveProfile {
        label: prof.label.clone(),
        base_dir: prof.base_dir.clone(),
        port: prof.port,
    };
    let path = active_file(home);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let json = serde_json::to_string_pretty(&active).map_err(|e| format!("Serialize error: {e}"))?;
    fs::write(&path, json).map_err(|e| format!("Failed to write active-account.json: {e}"))?;
    let _ = Command::new("systemctl")
        .args(["--user", "restart", "deepai-orch-bridge.service"])
        .status();
    Ok(format!(
        "Switched bridge & ACP to '{}' (port {})",
        prof.label, prof.port
    ))
}

fn unpin_active(home: &Path) -> Result<String, String> {
    let path = active_file(home);
    let existed = path.exists();
    if existed {
        fs::remove_file(&path).map_err(|e| format!("Failed to remove active-account.json: {e}"))?;
        let _ = Command::new("systemctl")
            .args(["--user", "restart", "deepai-orch-bridge.service"])
            .status();
        Ok("Unpinned profile — bridge & ACP now use automatic failover order".into())
    } else {
        Ok("No profile is currently pinned (already using auto order)".into())
    }
}

fn create_profile(home: &Path, raw_name: &str) -> Result<String, String> {
    let name: String = raw_name
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    if name.is_empty() || name == "default" {
        return Err("Enter a valid profile name (not 'default').".into());
    }
    let state = load_state(home);
    let dir = accounts_root(home).join(&name);
    fs::create_dir_all(&dir).map_err(|e| format!("Failed to create dir: {e}"))?;
    let port = state.profiles.iter().map(|p| p.port).max().unwrap_or(3773) + 1;
    let _ = fs::write(dir.join(".orch-port"), port.to_string());
    Ok(format!("Created profile '{name}' on port {port}"))
}

fn launch_headless(home: &Path, prof: &ProfileEntry) -> Result<String, String> {
    let base = Path::new(&prof.base_dir);
    let _ = fs::write(base.join(".orch-port"), prof.port.to_string());
    let mut child = Command::new(deepai_bin(home))
        .args([
            "serve",
            "--no-browser",
            "--base-dir",
            &prof.base_dir,
            "--port",
            &prof.port.to_string(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("Failed to launch headless: {e}"))?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(format!(
        "Started headless server for '{}' on 127.0.0.1:{}",
        prof.label, prof.port
    ))
}

fn launch_desktop(prof: &ProfileEntry) -> Result<String, String> {
    let base = Path::new(&prof.base_dir);
    let _ = fs::write(base.join(".orch-port"), prof.port.to_string());
    if tcp_alive(prof.port) {
        let _ = stop_headless_for_profile(prof);
        for _ in 0..25 {
            if !tcp_alive(prof.port) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    let mut cmd = Command::new("/opt/DeepAI Code/deepai-code");
    cmd.env("T3CODE_HOME", &prof.base_dir)
        .env("T3CODE_PORT", prof.port.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if prof.label != "default" {
        cmd.arg(format!(
            "--user-data-dir={}",
            base.join("electron-userdata").to_string_lossy()
        ));
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to launch desktop app: {e}"))?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(format!("Opened DeepAI Code desktop for '{}'", prof.label))
}

fn load_sessions(home: &Path, prof: &ProfileEntry) -> String {
    match Command::new(deepai_bin(home))
        .args(["auth", "session", "list", "--base-dir", &prof.base_dir])
        .output()
    {
        Ok(out) => {
            let txt = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            if !txt.is_empty() { txt } else { err }
        }
        Err(e) => format!("Failed: {e}"),
    }
}

fn tcp_alive(port: u16) -> bool {
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    TcpStream::connect_timeout(&addr, Duration::from_millis(120)).is_ok()
}

fn read_profile_port(dir: &Path) -> Option<u16> {
    fs::read_to_string(dir.join(".orch-port"))
        .ok()
        .and_then(|s| s.trim().parse::<u16>().ok())
}

fn count_models(base_dir: &Path) -> usize {
    let path = base_dir.join("userdata/deepai/pi/deepai/models.json");
    let Ok(raw) = fs::read_to_string(path) else {
        return 0;
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return 0;
    };
    v.pointer("/providers/deepai/models")
        .and_then(|m| m.as_array())
        .map(|a| a.len())
        .unwrap_or(0)
}

fn http_get_bridge(path: &str) -> Option<String> {
    let addr: SocketAddr = ([127, 0, 0, 1], 8899).into();
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(250)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(4)));
    let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:8899\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).ok()?;
    let mut buf = String::new();
    let _ = stream.read_to_string(&mut buf);
    buf.split_once("\r\n\r\n").map(|(_, body)| body.to_string())
}

fn probe_bridge() -> BridgeHealth {
    let service_active = Command::new("systemctl")
        .args(["--user", "is-active", "--quiet", "deepai-orch-bridge.service"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    let mut h = BridgeHealth {
        service_active,
        ..Default::default()
    };

    if let Some(body) = http_get_bridge("/health") {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&body) {
            h.http_ok = v.get("ok").and_then(|x| x.as_bool()).unwrap_or(false);
            h.ws_connected = v
                .get("ws_connected")
                .and_then(|x| x.as_bool())
                .unwrap_or(false);
            h.models_count = v
                .get("models_count")
                .and_then(|x| x.as_u64())
                .unwrap_or(0) as usize;
            h.mode = v
                .get("mode")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            h.strict_tools = v
                .get("strict_tools")
                .and_then(|x| x.as_bool())
                .unwrap_or(false);
            h.error = v
                .get("error")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            if let Some(arr) = v.get("profiles").and_then(|x| x.as_array()) {
                for item in arr {
                    let Some(label) = item.get("label").and_then(|x| x.as_str()) else {
                        continue;
                    };
                    let acct = item.get("account").unwrap_or(&serde_json::Value::Null);
                    let st = acct.get("status").unwrap_or(&serde_json::Value::Null);
                    let al = st.get("allowance").unwrap_or(&serde_json::Value::Null);
                    let hs = acct.get("historySync").unwrap_or(&serde_json::Value::Null);
                    let info = AccountInfo {
                        signed_in: st.get("signedIn").and_then(|x| x.as_bool()).unwrap_or(false),
                        username: st.get("username").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                        account_id: st.get("accountId").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                        is_pro: st.get("isPro").and_then(|x| x.as_bool()).unwrap_or(false),
                        plan: st.get("plan").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                        balance: al.get("balance").and_then(|x| x.as_str()).unwrap_or("0").to_string(),
                        granted: al.get("granted").and_then(|x| x.as_str()).unwrap_or("0").to_string(),
                        refresh_at: al.get("refreshAt").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                        allowance_enabled: al.get("enabled").and_then(|x| x.as_bool()).unwrap_or(false),
                        allowance_stale: st.get("allowanceStale").and_then(|x| x.as_bool()).unwrap_or(false),
                        cloud_sync: st.get("cloudSyncEnabled").and_then(|x| x.as_bool()).unwrap_or(false),
                        analytics: st.get("analyticsEnabled").and_then(|x| x.as_bool()).unwrap_or(false),
                        history_pending: hs.get("pending").and_then(|x| x.as_u64()).unwrap_or(0),
                        history_quarantined: hs.get("quarantined").and_then(|x| x.as_u64()).unwrap_or(0),
                        history_warning: hs.get("warning").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                        health_state: item.get("health_state").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                        health_until: item.get("health_until").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                        health_strikes: item.get("health_strikes").and_then(|x| x.as_u64()).unwrap_or(0),
                        in_flight: item.get("in_flight").and_then(|x| x.as_bool()).unwrap_or(false),
                        ws_connected: item.get("ws_connected").and_then(|x| x.as_bool()).unwrap_or(false),
                        last_ok: item.get("last_ok").and_then(|x| x.as_u64()).unwrap_or(0),
                        last_error: item.get("last_error").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                    };
                    h.accounts_by_label.insert(label.to_string(), info);
                }
            }
        }
    }
    h
}

fn stop_headless_for_dir(base_dir: &Path) -> bool {
    let needle = format!("--base-dir {}", base_dir.to_string_lossy());
    Command::new("pkill")
        .args(["-f", &needle])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn stop_headless_for_profile(prof: &ProfileEntry) -> bool {
    let mut stopped = false;
    if prof.label == "default"
        && Command::new("systemctl")
            .args(["--user", "stop", "deepai-headless.service"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    {
        stopped = true;
    }
    if stop_headless_for_dir(Path::new(&prof.base_dir)) {
        stopped = true;
    }
    stopped
}

fn state_file_path(home: &Path) -> PathBuf {
    if let Ok(p) = std::env::var("ORCH_BRIDGE_STATE_FILE") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    home.join(".cache/deepai-transport/orch-bridge-state.json")
}

fn clear_health_mark(home: &Path, label: &str) -> Result<bool, String> {
    let path = state_file_path(home);
    let Ok(raw) = fs::read_to_string(&path) else {
        return Ok(false);
    };
    let mut v: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| format!("parse state file: {e}"))?;
    let Some(obj) = v.as_object_mut() else {
        return Ok(false);
    };
    let removed = obj.remove(label).is_some();
    if removed {
        let out = serde_json::to_string_pretty(&v).map_err(|e| e.to_string())?;
        fs::write(&path, out).map_err(|e| e.to_string())?;
    }
    Ok(removed)
}

fn delete_profile_dir(home: &Path, prof: &ProfileEntry) -> Result<String, String> {
    if prof.label == "default" {
        return Err("Cannot delete the 'default' profile".into());
    }
    let base = Path::new(&prof.base_dir);
    let _ = stop_headless_for_dir(base);
    fs::remove_dir_all(base).map_err(|e| e.to_string())?;

    let af = active_file(home);
    if let Ok(raw) = fs::read_to_string(&af) {
        if let Ok(parsed) = serde_json::from_str::<ActiveProfile>(&raw) {
            if parsed.label == prof.label {
                let default_active = ActiveProfile {
                    label: "default".into(),
                    base_dir: home.join(".deepai-code").to_string_lossy().to_string(),
                    port: 3773,
                };
                if let Ok(json) = serde_json::to_string_pretty(&default_active) {
                    let _ = fs::write(&af, json);
                }
                let _ = Command::new("systemctl")
                    .args(["--user", "restart", "deepai-orch-bridge.service"])
                    .status();
            }
        }
    }
    Ok(format!("Deleted profile '{}'", prof.label))
}

fn json_err(code: StatusCode, msg: impl Into<String>) -> (StatusCode, Json<serde_json::Value>) {
    (code, Json(serde_json::json!({ "error": msg.into() })))
}

async fn api_index() -> Html<&'static str> {
    Html(INDEX_HTML)
}

async fn api_state() -> Json<ControlState> {
    let home = home_dir();
    let state = tokio::task::spawn_blocking(move || load_state(&home))
        .await
        .unwrap_or_else(|_| load_state(&home_dir()));
    Json(state)
}

fn journal_file_path(home: &Path) -> PathBuf {
    if let Ok(p) = std::env::var("ORCH_BRIDGE_LOG_FILE") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    home.join(".cache/deepai-transport/orch-bridge-8899.jsonl")
}

async fn api_journal() -> Json<serde_json::Value> {
    let res = tokio::task::spawn_blocking(|| {
        let home = home_dir();
        let path = journal_file_path(&home);
        let raw = fs::read_to_string(&path).unwrap_or_default();
        let mut entries: Vec<serde_json::Value> = raw
            .lines()
            .filter(|l| !l.trim().is_empty())
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .collect();
        entries.reverse();
        entries.truncate(200);
        serde_json::json!({
            "path": path.to_string_lossy(),
            "entries": entries,
        })
    })
    .await
    .unwrap_or_else(|_| serde_json::json!({ "path": "", "entries": [] }));
    Json(res)
}

fn read_profile_model_ids(base_dir: &Path) -> Vec<String> {
    let path = base_dir.join("userdata/deepai/pi/deepai/models.json");
    let Ok(raw) = fs::read_to_string(path) else {
        return vec![];
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return vec![];
    };
    v.pointer("/providers/deepai/models")
        .and_then(|m| m.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|m| m.get("id").and_then(|x| x.as_str()).map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default()
}

async fn api_models() -> Json<serde_json::Value> {
    let res = tokio::task::spawn_blocking(|| {
        let home = home_dir();
        let state = load_state(&home);
        let mut availability: HashMap<String, Vec<String>> = HashMap::new();
        for p in &state.profiles {
            availability.insert(p.label.clone(), read_profile_model_ids(Path::new(&p.base_dir)));
        }

        let mut source = "bridge";
        let models: Vec<serde_json::Value> = if let Some(body) = http_get_bridge("/v1/models") {
            serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v.get("data").and_then(|d| d.as_array()).cloned())
                .unwrap_or_default()
        } else {
            source = "local";
            let active_dir = PathBuf::from(&state.active.base_dir);
            let path = active_dir.join("userdata/deepai/pi/deepai/models.json");
            fs::read_to_string(path)
                .ok()
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
                .and_then(|v| v.pointer("/providers/deepai/models").and_then(|m| m.as_array()).cloned())
                .unwrap_or_default()
        };

        serde_json::json!({
            "source": source,
            "models": models,
            "availability": availability,
            "profiles": state.profiles.iter().map(|p| p.label.clone()).collect::<Vec<_>>(),
        })
    })
    .await
    .unwrap_or_else(|_| serde_json::json!({ "source": "error", "models": [], "availability": {}, "profiles": [] }));
    Json(res)
}

async fn api_logs() -> Json<serde_json::Value> {
    let res = tokio::task::spawn_blocking(|| {
        match Command::new("journalctl")
            .args(["--user", "-u", "deepai-orch-bridge.service", "-n", "200", "--no-pager"])
            .output()
        {
            Ok(out) => {
                let text = String::from_utf8_lossy(&out.stdout).to_string();
                let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                serde_json::json!({
                    "ok": out.status.success(),
                    "output": if !text.trim().is_empty() { text } else { err },
                })
            }
            Err(e) => serde_json::json!({ "ok": false, "output": format!("Failed to run journalctl: {e}") }),
        }
    })
    .await
    .unwrap_or_else(|_| serde_json::json!({ "ok": false, "output": "Task failed" }));
    Json(res)
}

async fn api_bridge_action(
    AxumPath(action): AxumPath<String>,
) -> Result<Json<ActionResponse>, (StatusCode, Json<serde_json::Value>)> {
    if !matches!(action.as_str(), "start" | "restart" | "stop") {
        return Err(json_err(StatusCode::BAD_REQUEST, format!("Unknown bridge action '{action}'")));
    }
    let msg = tokio::task::spawn_blocking(move || {
        let _ = Command::new("systemctl")
            .args(["--user", &action, "deepai-orch-bridge.service"])
            .status();
        let state = load_state(&home_dir());
        ActionResponse {
            message: format!("Bridge service: {action}"),
            state,
        }
    })
    .await
    .map_err(|e| json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(msg))
}

async fn api_create_profile(
    Json(req): Json<CreateProfileReq>,
) -> Result<Json<ActionResponse>, (StatusCode, Json<serde_json::Value>)> {
    let res = tokio::task::spawn_blocking(move || {
        let home = home_dir();
        let message = create_profile(&home, &req.name)?;
        Ok::<_, String>(ActionResponse {
            message,
            state: load_state(&home),
        })
    })
    .await
    .map_err(|e| json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    res.map(Json).map_err(|e| json_err(StatusCode::BAD_REQUEST, e))
}

async fn api_unpin_profile() -> Result<Json<ActionResponse>, (StatusCode, Json<serde_json::Value>)> {
    let res = tokio::task::spawn_blocking(|| {
        let home = home_dir();
        let message = unpin_active(&home)?;
        Ok::<_, String>(ActionResponse {
            message,
            state: load_state(&home),
        })
    })
    .await
    .map_err(|e| json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    res.map(Json).map_err(|e| json_err(StatusCode::BAD_REQUEST, e))
}

async fn api_activate_profile(
    AxumPath(label): AxumPath<String>,
) -> Result<Json<ActionResponse>, (StatusCode, Json<serde_json::Value>)> {
    let res = tokio::task::spawn_blocking(move || {
        let home = home_dir();
        let prof = find_profile(&home, &label).ok_or_else(|| format!("Unknown profile '{label}'"))?;
        let message = set_active(&home, &prof)?;
        Ok::<_, String>(ActionResponse {
            message,
            state: load_state(&home),
        })
    })
    .await
    .map_err(|e| json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    res.map(Json).map_err(|e| json_err(StatusCode::BAD_REQUEST, e))
}

async fn api_headless_start(
    AxumPath(label): AxumPath<String>,
) -> Result<Json<ActionResponse>, (StatusCode, Json<serde_json::Value>)> {
    let res = tokio::task::spawn_blocking(move || {
        let home = home_dir();
        let prof = find_profile(&home, &label).ok_or_else(|| format!("Unknown profile '{label}'"))?;
        let message = launch_headless(&home, &prof)?;
        Ok::<_, String>(ActionResponse {
            message,
            state: load_state(&home),
        })
    })
    .await
    .map_err(|e| json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    res.map(Json).map_err(|e| json_err(StatusCode::BAD_REQUEST, e))
}

async fn api_headless_stop(
    AxumPath(label): AxumPath<String>,
) -> Result<Json<ActionResponse>, (StatusCode, Json<serde_json::Value>)> {
    let res = tokio::task::spawn_blocking(move || {
        let home = home_dir();
        let prof = find_profile(&home, &label).ok_or_else(|| format!("Unknown profile '{label}'"))?;
        let message = if stop_headless_for_profile(&prof) {
            format!("Stopped headless server for '{}'", prof.label)
        } else {
            format!("No headless server process matched '{}'", prof.label)
        };
        Ok::<_, String>(ActionResponse {
            message,
            state: load_state(&home),
        })
    })
    .await
    .map_err(|e| json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    res.map(Json).map_err(|e| json_err(StatusCode::BAD_REQUEST, e))
}

async fn api_desktop(
    AxumPath(label): AxumPath<String>,
) -> Result<Json<ActionResponse>, (StatusCode, Json<serde_json::Value>)> {
    let res = tokio::task::spawn_blocking(move || {
        let home = home_dir();
        let prof = find_profile(&home, &label).ok_or_else(|| format!("Unknown profile '{label}'"))?;
        let message = launch_desktop(&prof)?;
        Ok::<_, String>(ActionResponse {
            message,
            state: load_state(&home),
        })
    })
    .await
    .map_err(|e| json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    res.map(Json).map_err(|e| json_err(StatusCode::BAD_REQUEST, e))
}

async fn api_sessions(
    AxumPath(label): AxumPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let res = tokio::task::spawn_blocking(move || {
        let home = home_dir();
        let prof = find_profile(&home, &label).ok_or_else(|| format!("Unknown profile '{label}'"))?;
        Ok::<_, String>(load_sessions(&home, &prof))
    })
    .await
    .map_err(|e| json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    res.map(|output| Json(serde_json::json!({ "output": output })))
        .map_err(|e| json_err(StatusCode::NOT_FOUND, e))
}

async fn api_clear_marks(
    AxumPath(label): AxumPath<String>,
) -> Result<Json<ActionResponse>, (StatusCode, Json<serde_json::Value>)> {
    let res = tokio::task::spawn_blocking(move || {
        let home = home_dir();
        let message = match clear_health_mark(&home, &label)? {
            true => {
                let _ = Command::new("systemctl")
                    .args(["--user", "restart", "deepai-orch-bridge.service"])
                    .status();
                format!("Cleared quota/overload marks for '{label}'")
            }
            false => format!("'{label}' has no marks to clear"),
        };
        Ok::<_, String>(ActionResponse {
            message,
            state: load_state(&home),
        })
    })
    .await
    .map_err(|e| json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    res.map(Json).map_err(|e| json_err(StatusCode::BAD_REQUEST, e))
}

fn state_db_path(base_dir: &Path) -> PathBuf {
    base_dir.join("userdata/statev2.sqlite")
}

fn list_threads(prof: &ProfileEntry) -> Result<Vec<ThreadEntry>, String> {
    let db = state_db_path(Path::new(&prof.base_dir));
    if !db.exists() {
        return Ok(vec![]);
    }
    let script = r#"
import sqlite3, json, sys
db = sys.argv[1]
con = sqlite3.connect(f'file:{db}?mode=ro', uri=True, timeout=10)
has_tbl = con.execute(
    "SELECT 1 FROM sqlite_master WHERE type='table' AND name='orchestration_v2_projection_threads'"
).fetchone()
if not has_tbl:
    print("[]")
    sys.exit(0)
rows = con.execute('''
    SELECT t.thread_id, t.title, t.created_at, t.updated_at, t.deleted_at, t.payload_json,
           (SELECT COUNT(*) FROM orchestration_v2_projection_messages m WHERE m.thread_id = t.thread_id)
    FROM orchestration_v2_projection_threads t
    ORDER BY COALESCE(t.deleted_at, t.updated_at, t.created_at) DESC
''').fetchall()
out = []
for tid, title, created_at, updated_at, deleted_at, payload_json, msg_count in rows:
    model = ""
    try:
        p = json.loads(payload_json or "{}")
        model = (p.get("modelSelection") or {}).get("model") or ""
    except Exception:
        pass
    out.append({
        "thread_id": tid or "",
        "title": title or "(untitled)",
        "model": model,
        "created_at": created_at or "",
        "updated_at": updated_at or "",
        "deleted_at": deleted_at,
        "msg_count": int(msg_count or 0),
    })
con.close()
print(json.dumps(out))
"#;
    let out = Command::new("python3")
        .args(["-c", script, &db.to_string_lossy()])
        .output()
        .map_err(|e| format!("Failed to run python3: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() { "Failed to read statev2.sqlite".into() } else { err });
    }
    serde_json::from_slice::<Vec<ThreadEntry>>(&out.stdout)
        .map_err(|e| format!("Parse threads JSON failed: {e}"))
}

fn set_thread_deleted(prof: &ProfileEntry, thread_id: &str, deleted: bool) -> Result<String, String> {
    let tid = thread_id.trim();
    if tid.is_empty() {
        return Err("Missing thread_id".into());
    }
    let db = state_db_path(Path::new(&prof.base_dir));
    if !db.exists() {
        return Err("statev2.sqlite not found for this profile".into());
    }
    let script = r#"
import sqlite3, json, sys, datetime
db, tid, mode = sys.argv[1], sys.argv[2], sys.argv[3]
con = sqlite3.connect(db, timeout=10)
row = con.execute(
    'SELECT title, payload_json FROM orchestration_v2_projection_threads WHERE thread_id = ?',
    (tid,),
).fetchone()
if not row:
    con.close()
    sys.stderr.write(f"Thread not found: {tid}")
    sys.exit(2)
title, payload_json = row
p = json.loads(payload_json or "{}")
if mode == "delete":
    ts = datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.%f")[:-3] + "Z"
    p["deletedAt"] = ts
    con.execute(
        'UPDATE orchestration_v2_projection_threads SET deleted_at = ?, payload_json = ? WHERE thread_id = ?',
        (ts, json.dumps(p, separators=(",", ":")), tid),
    )
    msg = f"Deleted '{title}' ({tid[:8]}) — restart DeepAI Code to refresh sidebar"
else:
    p["deletedAt"] = None
    con.execute(
        'UPDATE orchestration_v2_projection_threads SET deleted_at = NULL, payload_json = ? WHERE thread_id = ?',
        (json.dumps(p, separators=(",", ":")), tid),
    )
    msg = f"Restored '{title}' ({tid[:8]}) — restart DeepAI Code to refresh sidebar"
con.commit()
con.close()
print(msg)
"#;
    let mode = if deleted { "delete" } else { "restore" };
    let out = Command::new("python3")
        .args(["-c", script, &db.to_string_lossy(), tid, mode])
        .output()
        .map_err(|e| format!("Failed to run python3: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() { "Failed to update thread".into() } else { err });
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

async fn api_threads(
    AxumPath(label): AxumPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let res = tokio::task::spawn_blocking(move || {
        let home = home_dir();
        let prof = find_profile(&home, &label).ok_or_else(|| format!("Unknown profile '{label}'"))?;
        list_threads(&prof)
    })
    .await
    .map_err(|e| json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    res.map(|threads| Json(serde_json::json!({ "threads": threads })))
        .map_err(|e| json_err(StatusCode::BAD_REQUEST, e))
}

async fn api_restore_thread(
    AxumPath((label, thread_id)): AxumPath<(String, String)>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let res = tokio::task::spawn_blocking(move || {
        let home = home_dir();
        let prof = find_profile(&home, &label).ok_or_else(|| format!("Unknown profile '{label}'"))?;
        let message = set_thread_deleted(&prof, &thread_id, false)?;
        let threads = list_threads(&prof)?;
        Ok::<_, String>((message, threads))
    })
    .await
    .map_err(|e| json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    res.map(|(message, threads)| Json(serde_json::json!({ "message": message, "threads": threads })))
        .map_err(|e| json_err(StatusCode::BAD_REQUEST, e))
}

async fn api_delete_thread(
    AxumPath((label, thread_id)): AxumPath<(String, String)>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let res = tokio::task::spawn_blocking(move || {
        let home = home_dir();
        let prof = find_profile(&home, &label).ok_or_else(|| format!("Unknown profile '{label}'"))?;
        let message = set_thread_deleted(&prof, &thread_id, true)?;
        let threads = list_threads(&prof)?;
        Ok::<_, String>((message, threads))
    })
    .await
    .map_err(|e| json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    res.map(|(message, threads)| Json(serde_json::json!({ "message": message, "threads": threads })))
        .map_err(|e| json_err(StatusCode::BAD_REQUEST, e))
}

async fn api_delete_profile(
    AxumPath(label): AxumPath<String>,
) -> Result<Json<ActionResponse>, (StatusCode, Json<serde_json::Value>)> {
    let res = tokio::task::spawn_blocking(move || {
        let home = home_dir();
        let prof = find_profile(&home, &label).ok_or_else(|| format!("Unknown profile '{label}'"))?;
        let message = delete_profile_dir(&home, &prof)?;
        Ok::<_, String>(ActionResponse {
            message,
            state: load_state(&home),
        })
    })
    .await
    .map_err(|e| json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    res.map(Json).map_err(|e| json_err(StatusCode::BAD_REQUEST, e))
}

fn print_snapshot() {
    let state = load_state(&home_dir());
    println!(
        "bridge: {} | ws: {} | models: {} | active: {}",
        if state.health.http_ok {
            "ok"
        } else if state.health.service_active {
            "starting"
        } else {
            "down"
        },
        if state.health.ws_connected {
            "connected"
        } else {
            "disconnected"
        },
        state.health.models_count,
        state.active.label
    );
    println!(
        "{:<12} {:<6} {:<6} {:<20} {:<18} {:<14}",
        "PROFILE", "PORT", "LIVE", "USER", "BALANCE", "MARK"
    );
    for p in &state.profiles {
        let label_disp = if state.active.label == p.label {
            format!("{}*", p.label)
        } else {
            p.label.clone()
        };
        let acct = state.health.accounts_by_label.get(&p.label);
        let user = acct
            .map(|a| {
                if a.username.is_empty() {
                    "-"
                } else {
                    a.username.as_str()
                }
            })
            .unwrap_or("-");
        let bal = acct
            .map(|a| format!("{}/{}", a.balance, a.granted))
            .unwrap_or_else(|| "-".into());
        let mark = acct
            .map(|a| {
                if a.health_state.is_empty() {
                    "ok"
                } else {
                    a.health_state.as_str()
                }
            })
            .unwrap_or("-");
        println!(
            "{:<12} {:<6} {:<6} {:<20} {:<18} {:<14}",
            label_disp,
            p.port,
            if p.port_live { "yes" } else { "no" },
            user,
            bal,
            mark
        );
    }
}

fn cli_dispatch(args: &[String]) -> Option<i32> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "Usage: deepai-control [--port <port>] [--no-open] [--snapshot | --use <label> | --unpin | --delete <label> | --clear-health <label>]"
        );
        return Some(0);
    }
    if args.iter().any(|a| a == "--snapshot") {
        print_snapshot();
        return Some(0);
    }
    let home = home_dir();
    if args.iter().any(|a| a == "--unpin") {
        match unpin_active(&home) {
            Ok(msg) => {
                println!("{msg}");
                return Some(0);
            }
            Err(e) => {
                eprintln!("{e}");
                return Some(1);
            }
        }
    }
    let flag = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1));
    if let Some(label) = flag("--use") {
        if let Some(prof) = find_profile(&home, label) {
            match set_active(&home, &prof) {
                Ok(msg) => {
                    println!("{msg}");
                    return Some(0);
                }
                Err(e) => {
                    eprintln!("{e}");
                    return Some(1);
                }
            }
        }
        eprintln!("Unknown profile '{label}'");
        return Some(1);
    }
    if let Some(label) = flag("--delete") {
        if let Some(prof) = find_profile(&home, label) {
            match delete_profile_dir(&home, &prof) {
                Ok(msg) => {
                    println!("{msg}");
                    return Some(0);
                }
                Err(e) => {
                    eprintln!("Delete failed: {e}");
                    return Some(1);
                }
            }
        }
        eprintln!("Unknown profile '{label}'");
        return Some(1);
    }
    if let Some(label) = flag("--clear-health") {
        match clear_health_mark(&home, label) {
            Ok(true) => {
                let _ = Command::new("systemctl")
                    .args(["--user", "restart", "deepai-orch-bridge.service"])
                    .status();
                println!("Cleared marks for '{label}'");
                return Some(0);
            }
            Ok(false) => {
                println!("'{label}' has no marks");
                return Some(0);
            }
            Err(e) => {
                eprintln!("Clear health failed: {e}");
                return Some(1);
            }
        }
    }
    None
}

fn open_browser(url: &str) {
    let _ = Command::new("xdg-open")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

#[tokio::main]
async fn main() {
    let argv: Vec<String> = std::env::args().collect();
    if let Some(code) = cli_dispatch(&argv) {
        std::process::exit(code);
    }

    let port: u16 = argv
        .iter()
        .position(|a| a == "--port")
        .and_then(|i| argv.get(i + 1))
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_UI_PORT);
    let no_open = argv.iter().any(|a| a == "--no-open");

    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let url = format!("http://{addr}/");

    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
            println!("DeepAI Code Control is already running at {url}");
            if !no_open {
                open_browser(&url);
            }
            return;
        }
        Err(e) => {
            eprintln!("Failed to bind {addr}: {e}");
            std::process::exit(1);
        }
    };

    let app = Router::new()
        .route("/", get(api_index))
        .route("/api/state", get(api_state))
        .route("/api/journal", get(api_journal))
        .route("/api/models", get(api_models))
        .route("/api/logs", get(api_logs))
        .route("/api/bridge/{action}", post(api_bridge_action))
        .route("/api/profiles", post(api_create_profile))
        .route("/api/profiles/unpin", post(api_unpin_profile))
        .route("/api/profiles/{label}", delete(api_delete_profile))
        .route("/api/profiles/{label}/activate", post(api_activate_profile))
        .route(
            "/api/profiles/{label}/headless/start",
            post(api_headless_start),
        )
        .route(
            "/api/profiles/{label}/headless/stop",
            post(api_headless_stop),
        )
        .route("/api/profiles/{label}/desktop", post(api_desktop))
        .route("/api/profiles/{label}/sessions", get(api_sessions))
        .route("/api/profiles/{label}/threads", get(api_threads))
        .route(
            "/api/profiles/{label}/threads/{thread_id}",
            delete(api_delete_thread),
        )
        .route(
            "/api/profiles/{label}/threads/{thread_id}/restore",
            post(api_restore_thread),
        )
        .route("/api/profiles/{label}/clear-marks", post(api_clear_marks));

    println!("DeepAI Code Control running at {url}");
    if !no_open {
        open_browser(&url);
    }

    if let Err(e) = axum::serve(listener, app).await {
        eprintln!("Server error: {e}");
        std::process::exit(1);
    }
}
