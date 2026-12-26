use eframe::egui;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ActiveProfile {
    label: String,
    base_dir: String,
    port: u16,
}

#[derive(Clone, Debug)]
struct ProfileEntry {
    label: String,
    base_dir: PathBuf,
    port: u16,
    port_live: bool,
    model_count: usize,
}

#[derive(Clone, Debug, Default)]
struct AccountInfo {
    signed_in: bool,
    username: String,
    account_id: String,
    is_pro: bool,
    balance: String,
    granted: String,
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
}

#[derive(Clone, Debug, Default)]
struct BridgeHealth {
    service_active: bool,
    http_ok: bool,
    ws_connected: bool,
    models_count: usize,
    error: String,
    accounts_by_label: std::collections::HashMap<String, AccountInfo>,
}

struct ControlApp {
    home: PathBuf,
    profiles: Vec<ProfileEntry>,
    active: ActiveProfile,
    health: BridgeHealth,
    new_profile_name: String,
    sessions_output: String,
    status_banner: String,
    confirm_delete: Option<(String, Instant)>,
    last_refresh: Instant,
}

impl ControlApp {
    fn new() -> Self {
        let home = PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/tmp".into()));
        let mut app = Self {
            home,
            profiles: Vec::new(),
            active: ActiveProfile {
                label: "default".into(),
                base_dir: String::new(),
                port: 3773,
            },
            health: BridgeHealth::default(),
            new_profile_name: String::new(),
            sessions_output: String::new(),
            status_banner: String::new(),
            confirm_delete: None,
            last_refresh: Instant::now() - Duration::from_secs(60),
        };
        app.refresh();
        app
    }

    fn active_file(&self) -> PathBuf {
        self.home.join(".cache/deepai-transport/active-account.json")
    }

    fn accounts_root(&self) -> PathBuf {
        self.home.join(".local/share/deepai-accounts")
    }

    fn deepai_bin(&self) -> PathBuf {
        self.home.join(".deepai-code/bin/deepai")
    }

    fn refresh(&mut self) {
        self.last_refresh = Instant::now();
        let default_dir = self.home.join(".deepai-code");

        if let Ok(raw) = fs::read_to_string(self.active_file()) {
            if let Ok(parsed) = serde_json::from_str::<ActiveProfile>(&raw) {
                self.active = parsed;
            }
        } else {
            self.active = ActiveProfile {
                label: "default".into(),
                base_dir: default_dir.to_string_lossy().to_string(),
                port: 3773,
            };
        }

        let mut list = vec![ProfileEntry {
            label: "default".into(),
            base_dir: default_dir.clone(),
            port: 3773,
            port_live: tcp_alive(3773),
            model_count: count_models(&default_dir),
        }];

        let mut next_port: u16 = 3774;
        if let Ok(entries) = fs::read_dir(self.accounts_root()) {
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
                list.push(ProfileEntry {
                    label,
                    port_live: tcp_alive(port),
                    model_count: count_models(&dir),
                    base_dir: dir,
                    port,
                });
            }
        }
        self.profiles = list;
        self.health = probe_bridge();
    }

    fn set_active(&mut self, prof: &ProfileEntry) {
        let active = ActiveProfile {
            label: prof.label.clone(),
            base_dir: prof.base_dir.to_string_lossy().to_string(),
            port: prof.port,
        };
        if let Some(parent) = self.active_file().parent() {
            let _ = fs::create_dir_all(parent);
        }
        match serde_json::to_string_pretty(&active) {
            Ok(json) => {
                if let Err(e) = fs::write(self.active_file(), json) {
                    self.status_banner = format!("Failed to write active-account.json: {e}");
                    return;
                }
                self.active = active;
                let _ = Command::new("systemctl")
                    .args(["--user", "restart", "deepai-orch-bridge.service"])
                    .status();
                self.status_banner = format!(
                    "Switched bridge & ACP to '{}' (port {})",
                    prof.label, prof.port
                );
                self.refresh();
            }
            Err(e) => self.status_banner = format!("Serialize error: {e}"),
        }
    }

    fn create_profile(&mut self) {
        let name: String = self
            .new_profile_name
            .trim()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .collect();
        if name.is_empty() || name == "default" {
            self.status_banner = "Enter a valid profile name (not 'default').".into();
            return;
        }
        let dir = self.accounts_root().join(&name);
        if let Err(e) = fs::create_dir_all(&dir) {
            self.status_banner = format!("Failed to create dir: {e}");
            return;
        }
        let port = self
            .profiles
            .iter()
            .map(|p| p.port)
            .max()
            .unwrap_or(3773)
            + 1;
        let _ = fs::write(dir.join(".orch-port"), port.to_string());
        self.new_profile_name.clear();
        self.status_banner = format!("Created profile '{name}' on port {port}");
        self.refresh();
    }

    fn launch_headless(&mut self, prof: &ProfileEntry) {
        let _ = fs::write(prof.base_dir.join(".orch-port"), prof.port.to_string());
        match Command::new(self.deepai_bin())
            .args([
                "serve",
                "--no-browser",
                "--base-dir",
                &prof.base_dir.to_string_lossy(),
                "--port",
                &prof.port.to_string(),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(mut child) => {
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
                self.status_banner = format!(
                    "Started headless server for '{}' on 127.0.0.1:{}",
                    prof.label, prof.port
                );
            }
            Err(e) => self.status_banner = format!("Failed to launch headless: {e}"),
        }
    }

    fn stop_headless(&mut self, prof: &ProfileEntry) {
        if stop_headless_for_profile(prof) {
            self.status_banner = format!("Stopped headless server for '{}'", prof.label);
        } else {
            self.status_banner = format!("No headless server process matched '{}'", prof.label);
        }
        self.refresh();
    }

    fn delete_profile(&mut self, prof: &ProfileEntry) {
        match delete_profile_dir(&self.home, prof) {
            Ok(msg) => {
                self.confirm_delete = None;
                self.status_banner = msg;
                self.refresh();
            }
            Err(e) => self.status_banner = format!("Delete failed: {e}"),
        }
    }

    fn clear_marks(&mut self, label: &str) {
        match clear_health_mark(&self.home, label) {
            Ok(true) => {
                let _ = Command::new("systemctl")
                    .args(["--user", "restart", "deepai-orch-bridge.service"])
                    .status();
                self.status_banner = format!("Cleared quota/overload marks for '{label}'");
                self.refresh();
            }
            Ok(false) => self.status_banner = format!("'{label}' has no marks to clear"),
            Err(e) => self.status_banner = format!("Clear marks failed: {e}"),
        }
    }

    fn launch_desktop(&mut self, prof: &ProfileEntry) {
        let _ = fs::write(prof.base_dir.join(".orch-port"), prof.port.to_string());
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
                prof.base_dir.join("electron-userdata").to_string_lossy()
            ));
        }
        match cmd.spawn()
        {
            Ok(mut child) => {
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
                self.status_banner = format!("Opened DeepAI Code desktop for '{}'", prof.label);
            }
            Err(e) => self.status_banner = format!("Failed to launch desktop app: {e}"),
        }
    }

    fn load_sessions(&mut self, prof: &ProfileEntry) {
        match Command::new(self.deepai_bin())
            .args([
                "auth",
                "session",
                "list",
                "--base-dir",
                &prof.base_dir.to_string_lossy(),
            ])
            .output()
        {
            Ok(out) => {
                let txt = String::from_utf8_lossy(&out.stdout).trim().to_string();
                let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                self.sessions_output = if !txt.is_empty() { txt } else { err };
            }
            Err(e) => self.sessions_output = format!("Failed: {e}"),
        }
    }
}

impl eframe::App for ControlApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.last_refresh.elapsed() > Duration::from_secs(4) {
            self.refresh();
        }
        ctx.request_repaint_after(Duration::from_secs(4));

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.heading("DeepAI Code Control");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Refresh").clicked() {
                        self.refresh();
                    }
                });
            });
            ui.separator();

            // Bridge status card
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.horizontal(|ui| {
                    let dot = if self.health.http_ok && self.health.ws_connected {
                        egui::Color32::from_rgb(70, 200, 110)
                    } else if self.health.service_active {
                        egui::Color32::from_rgb(235, 180, 50)
                    } else {
                        egui::Color32::from_rgb(220, 75, 75)
                    };
                    ui.colored_label(dot, "●");
                    ui.strong("HTTP Bridge (127.0.0.1:8899)");
                    ui.label(format!(
                        "service: {} | ws: {} | models: {}",
                        if self.health.service_active { "active" } else { "inactive" },
                        if self.health.ws_connected { "connected" } else { "disconnected" },
                        self.health.models_count
                    ));
                });
                ui.horizontal(|ui| {
                    ui.label(format!(
                        "Active profile: {} ({}:{})",
                        self.active.label, "127.0.0.1", self.active.port
                    ));
                    if ui.button("Start").clicked() {
                        let _ = Command::new("systemctl")
                            .args(["--user", "start", "deepai-orch-bridge.service"])
                            .status();
                        self.refresh();
                    }
                    if ui.button("Restart").clicked() {
                        let _ = Command::new("systemctl")
                            .args(["--user", "restart", "deepai-orch-bridge.service"])
                            .status();
                        self.refresh();
                    }
                    if ui.button("Stop").clicked() {
                        let _ = Command::new("systemctl")
                            .args(["--user", "stop", "deepai-orch-bridge.service"])
                            .status();
                        self.refresh();
                    }
                });
                if !self.health.error.is_empty() {
                    ui.colored_label(egui::Color32::from_rgb(230, 120, 90), &self.health.error);
                }
            });

            ui.add_space(8.0);

            // Add profile bar
            ui.horizontal(|ui| {
                ui.label("New account profile:");
                ui.text_edit_singleline(&mut self.new_profile_name);
                if ui.button("Create").clicked() {
                    self.create_profile();
                }
            });

            ui.add_space(6.0);
            ui.strong("Account Profiles (--base-dir)");

            let profiles = self.profiles.clone();
            egui::ScrollArea::vertical().max_height(260.0).show(ui, |ui| {
                for prof in &profiles {
                    let is_active = self.active.label == prof.label;
                    egui::Frame::group(ui.style()).show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let dot = if prof.port_live {
                                egui::Color32::from_rgb(70, 200, 110)
                            } else {
                                egui::Color32::GRAY
                            };
                            ui.colored_label(dot, "●");
                            ui.strong(&prof.label);
                            if is_active {
                                ui.colored_label(egui::Color32::from_rgb(100, 180, 255), "[ACTIVE]");
                            }
                            ui.label(format!(
                                "port {} | {} | models: {}",
                                prof.port,
                                if prof.port_live { "live" } else { "stopped" },
                                prof.model_count
                            ));
                        });
                        ui.small(prof.base_dir.to_string_lossy().as_ref());
                        if let Some(acct) = self.health.accounts_by_label.get(&prof.label) {
                            let plan = if acct.is_pro { "Pro" } else { "Free" };
                            let stale = if acct.allowance_stale { " [stale]" } else { "" };
                            ui.label(format!(
                                "Account: @{} ({plan}, {}) | Theos: {} / {}{stale}",
                                if acct.username.is_empty() { "unknown" } else { &acct.username },
                                if acct.signed_in { "signed in" } else { "signed out" },
                                acct.balance,
                                acct.granted,
                            ));
                            ui.small(format!(
                                "Cloud sync: {} | Analytics: {} | History sync: pending={}, quarantined={}{}",
                                if acct.cloud_sync { "on" } else { "off" },
                                if acct.analytics { "on" } else { "off" },
                                acct.history_pending,
                                acct.history_quarantined,
                                if acct.history_warning.is_empty() {
                                    String::new()
                                } else {
                                    format!(" | warning: {}", acct.history_warning)
                                }
                            ));
                            if !acct.account_id.is_empty() {
                                let short_id = if acct.account_id.len() > 16 {
                                    &acct.account_id[..16]
                                } else {
                                    &acct.account_id
                                };
                                ui.small(format!("Account ID: {short_id}… | Allowance enabled: {}", acct.allowance_enabled));
                            }
                            if !acct.health_state.is_empty() && acct.health_state != "ok" {
                                ui.colored_label(
                                    egui::Color32::from_rgb(235, 130, 80),
                                    format!(
                                        "Bridge mark: {} (strikes: {}, until: {})",
                                        acct.health_state, acct.health_strikes, acct.health_until
                                    ),
                                );
                            }
                        }
                        ui.horizontal(|ui| {
                            if ui.button("Use for Bridge & ACP").clicked() {
                                self.set_active(prof);
                            }
                            if prof.port_live {
                                if ui.button("Stop Headless").clicked() {
                                    self.stop_headless(prof);
                                }
                            } else if ui.button("Start Headless (No Electron)").clicked() {
                                self.launch_headless(prof);
                            }
                            if ui.button("Open Desktop App").clicked() {
                                self.launch_desktop(prof);
                            }
                            if ui.button("Sessions").clicked() {
                                self.load_sessions(prof);
                            }
                            if self
                                .health
                                .accounts_by_label
                                .get(&prof.label)
                                .is_some_and(|a| !a.health_state.is_empty() && a.health_state != "ok")
                                && ui.button("Clear Marks").clicked()
                            {
                                self.clear_marks(&prof.label);
                            }
                            if prof.label != "default" {
                                let confirming = self
                                    .confirm_delete
                                    .as_ref()
                                    .map(|(l, t)| l == &prof.label && t.elapsed() < Duration::from_secs(10))
                                    .unwrap_or(false);
                                if confirming {
                                    let btn = egui::Button::new(
                                        egui::RichText::new("Confirm Delete?")
                                            .color(egui::Color32::from_rgb(255, 90, 90)),
                                    );
                                    if ui.add(btn).clicked() {
                                        self.delete_profile(prof);
                                    }
                                    if ui.button("Cancel").clicked() {
                                        self.confirm_delete = None;
                                    }
                                } else if ui.button("Delete…").clicked() {
                                    self.confirm_delete = Some((prof.label.clone(), Instant::now()));
                                    self.status_banner = format!(
                                        "Delete profile '{}'? Click 'Confirm Delete?' within 10s.",
                                        prof.label
                                    );
                                }
                            }
                        });
                    });
                }
            });

            if !self.status_banner.is_empty() {
                ui.add_space(6.0);
                ui.colored_label(egui::Color32::from_rgb(140, 210, 255), &self.status_banner);
            }

            if !self.sessions_output.is_empty() {
                ui.add_space(6.0);
                ui.strong("Auth Sessions");
                egui::ScrollArea::vertical().max_height(120.0).show(ui, |ui| {
                    ui.monospace(&self.sessions_output);
                });
            }
        });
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

    let addr: SocketAddr = ([127, 0, 0, 1], 8899).into();
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(250)) else {
        return h;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(4)));
    if stream
        .write_all(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1:8899\r\nConnection: close\r\n\r\n")
        .is_err()
    {
        return h;
    }
    let mut buf = String::new();
    let _ = stream.read_to_string(&mut buf);
    if let Some((_, body)) = buf.split_once("\r\n\r\n") {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(body) {
            h.http_ok = v.get("ok").and_then(|x| x.as_bool()).unwrap_or(false);
            h.ws_connected = v
                .get("ws_connected")
                .and_then(|x| x.as_bool())
                .unwrap_or(false);
            h.models_count = v
                .get("models_count")
                .and_then(|x| x.as_u64())
                .unwrap_or(0) as usize;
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
                    let Some(acct) = item.get("account") else {
                        continue;
                    };
                    if acct.is_null() {
                        continue;
                    }
                    let st = acct.get("status").unwrap_or(&serde_json::Value::Null);
                    let al = st.get("allowance").unwrap_or(&serde_json::Value::Null);
                    let hs = acct.get("historySync").unwrap_or(&serde_json::Value::Null);
                    let info = AccountInfo {
                        signed_in: st.get("signedIn").and_then(|x| x.as_bool()).unwrap_or(false),
                        username: st.get("username").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                        account_id: st.get("accountId").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                        is_pro: st.get("isPro").and_then(|x| x.as_bool()).unwrap_or(false),
                        balance: al.get("balance").and_then(|x| x.as_str()).unwrap_or("0").to_string(),
                        granted: al.get("granted").and_then(|x| x.as_str()).unwrap_or("0").to_string(),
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
    if prof.label == "default" {
        if Command::new("systemctl")
            .args(["--user", "stop", "deepai-headless.service"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
        {
            stopped = true;
        }
    }
    if stop_headless_for_dir(&prof.base_dir) {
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
    let _ = stop_headless_for_dir(&prof.base_dir);
    fs::remove_dir_all(&prof.base_dir).map_err(|e| e.to_string())?;

    let active_file = home.join(".cache/deepai-transport/active-account.json");
    if let Ok(raw) = fs::read_to_string(&active_file) {
        if let Ok(parsed) = serde_json::from_str::<ActiveProfile>(&raw) {
            if parsed.label == prof.label {
                let default_active = ActiveProfile {
                    label: "default".into(),
                    base_dir: home.join(".deepai-code").to_string_lossy().to_string(),
                    port: 3773,
                };
                if let Ok(json) = serde_json::to_string_pretty(&default_active) {
                    let _ = fs::write(&active_file, json);
                }
                let _ = Command::new("systemctl")
                    .args(["--user", "restart", "deepai-orch-bridge.service"])
                    .status();
            }
        }
    }
    Ok(format!("Deleted profile '{}'", prof.label))
}

fn print_snapshot() {
    let app = ControlApp::new();
    println!(
        "bridge: {} | ws: {} | models: {} | active: {}",
        if app.health.http_ok { "ok" } else if app.health.service_active { "starting" } else { "down" },
        if app.health.ws_connected { "connected" } else { "disconnected" },
        app.health.models_count,
        app.active.label
    );
    println!(
        "{:<12} {:<6} {:<6} {:<20} {:<18} {:<14}",
        "PROFILE", "PORT", "LIVE", "USER", "BALANCE", "MARK"
    );
    for p in &app.profiles {
        let label_disp = if app.active.label == p.label {
            format!("{}*", p.label)
        } else {
            p.label.clone()
        };
        let acct = app.health.accounts_by_label.get(&p.label);
        let user = acct
            .map(|a| if a.username.is_empty() { "-" } else { a.username.as_str() })
            .unwrap_or("-");
        let bal = acct
            .map(|a| format!("{}/{}", a.balance, a.granted))
            .unwrap_or_else(|| "-".into());
        let mark = acct
            .map(|a| if a.health_state.is_empty() { "ok" } else { a.health_state.as_str() })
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
            "Usage: deepai-control [--snapshot | --use <label> | --delete <label> | --clear-health <label>]"
        );
        return Some(0);
    }
    if args.iter().any(|a| a == "--snapshot") {
        print_snapshot();
        return Some(0);
    }
    let flag = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1));
    if let Some(label) = flag("--use") {
        let mut app = ControlApp::new();
        if let Some(prof) = app.profiles.iter().find(|p| &p.label == label).cloned() {
            app.set_active(&prof);
            println!("{}", app.status_banner);
            return Some(0);
        }
        eprintln!("Unknown profile '{label}'");
        return Some(1);
    }
    if let Some(label) = flag("--delete") {
        let app = ControlApp::new();
        if let Some(prof) = app.profiles.iter().find(|p| &p.label == label) {
            match delete_profile_dir(&app.home, prof) {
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
        let home = PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/tmp".into()));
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

fn main() -> eframe::Result<()> {
    let argv: Vec<String> = std::env::args().collect();
    if let Some(code) = cli_dispatch(&argv) {
        std::process::exit(code);
    }
    const ICON_RGBA: &[u8] = include_bytes!("../assets/deepai-accounts.rgba");
    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([680.0, 580.0])
        .with_title("DeepAI Code Control");
    if ICON_RGBA.len() == 256 * 256 * 4 {
        viewport = viewport.with_icon(egui::IconData {
            rgba: ICON_RGBA.to_vec(),
            width: 256,
            height: 256,
        });
    }
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    eframe::run_native(
        "DeepAI Code Control",
        options,
        Box::new(|_cc| Ok(Box::new(ControlApp::new()))),
    )
}
