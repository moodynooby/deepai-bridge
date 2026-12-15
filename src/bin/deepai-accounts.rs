//! DeepAI Accounts desktop app (egui).
//!
//! Lists bridge accounts (DAS1 secrets), shows live plan/credits from
//! upstream, launches the vendor GUI per account, restarts bridge services,
//! and signs in new accounts via the vendor PKCE loopback OAuth flow:
//! browser → /deepai_code/desktop_auth/ → 127.0.0.1 callback → code exchange
//! → DAS1 secret written. No model turns are sent except none at all here
//! (usage/catalog reads only).

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use deepai_bridge::accounts::{self, Account};
use eframe::egui;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const API2: &str = "https://api2.deepai.org";
const SIGNIN_ORIGIN: &str = "https://api.deepai.org";
const LANE: &str = "10";
const APP_BIN: &str = "/opt/DeepAI Code/deepai-code";

#[derive(Clone, Default)]
struct Usage {
    plan: String,
    is_pro: bool,
    credits: f64,
    balance: String,
    granted: String,
    refresh_at: String,
}

#[derive(Clone)]
struct Row {
    label: String,
    root: PathBuf,
    secret_path: PathBuf,
    account: Option<Account>,
    usage: Option<Usage>,
    error: String,
    bstate: String,
    buntil: String,
    bstrikes: u64,
}

impl Row {
    fn state_text(&self) -> String {
        if self.account.is_none() {
            return "no secret (pending login)".into();
        }
        match self.bstate.as_str() {
            "quota" => return format!("QUOTA until {}", self.buntil),
            "overload" => return format!("OVERLOAD x{} until {}", self.bstrikes, self.buntil),
            "error" if self.error.is_empty() => return "bridge error (see detail)".into(),
            "error" => {}
            _ => {}
        }
        if let Some(u) = &self.usage {
            let bal = if u.balance.is_empty() { format!("{:.1} credits", u.credits) } else { format!("bal={}", u.balance) };
            return format!("{} · {}", if u.plan.is_empty() { "ok" } else { &u.plan }, bal);
        }
        if self.error.is_empty() { "loaded".into() } else { self.error.clone() }
    }

    fn state_color(&self) -> Option<egui::Color32> {
        match self.bstate.as_str() {
            "quota" | "overload" => Some(egui::Color32::from_rgb(255, 150, 60)),
            "error" => Some(egui::Color32::from_rgb(255, 100, 100)),
            _ => None,
        }
    }
}

struct FetchAll {
    rows: Vec<(String, Option<Usage>, String)>,
    bridge_accounts: Option<usize>,
    bridge_detail: Vec<(String, String, String, u64)>, // label, state, until, strikes
    bridge_pin: Option<String>,
}

fn cache_file(env_key: &str, name: &str) -> PathBuf {
    if let Ok(v) = std::env::var(env_key) {
        return PathBuf::from(v);
    }
    PathBuf::from(format!(
        "{}/.cache/deepai-transport/{name}",
        std::env::var("HOME").unwrap_or_default()
    ))
}

fn state_file_path() -> PathBuf {
    cache_file("BRIDGE_STATE_FILE", "rust-bridge-state.json")
}

fn pin_file_path() -> PathBuf {
    cache_file("BRIDGE_PIN_FILE", "rust-bridge-pin.txt")
}

/// Remove a label's entry from the bridge health-state file.
/// Returns true if an entry was removed. Bridges must restart to pick it up.
fn clear_health(label: &str) -> Result<bool, String> {
    let path = state_file_path();
    if !path.exists() {
        return Ok(false);
    }
    let s = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
    let mut v: Value = serde_json::from_str(&s).map_err(|e| format!("state file corrupt: {e}"))?;
    let removed = v.as_object_mut().map(|m| m.remove(label).is_some()).unwrap_or(false);
    if removed {
        let out = serde_json::to_string(&v).map_err(|e| e.to_string())?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, out).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
    }
    Ok(removed)
}

/// Write (or clear, with None) the bridge pin file. Bridges must restart.
fn write_pin(label: Option<&str>) -> Result<(), String> {
    let path = pin_file_path();
    match label {
        Some(l) => {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            std::fs::write(&path, format!("{l}\n")).map_err(|e| e.to_string())
        }
        None => {
            if path.exists() {
                std::fs::remove_file(&path).map_err(|e| e.to_string())?;
            }
            Ok(())
        }
    }
}

/// Permanently delete an account. Guards: `a<N>` labels delete only their
/// own dir under the accounts dir (path-checked); `default` deletes only
/// its DAS1 secret file, never the whole ~/.deepai-code tree.
fn delete_account(row: &Row) -> Result<String, String> {
    if row.label == "default" {
        if row.secret_path.exists() {
            std::fs::remove_file(&row.secret_path).map_err(|e| format!("remove secret: {e}"))?;
            Ok(format!("deleted default account secret {}", row.secret_path.display()))
        } else {
            Err("default secret already gone".into())
        }
    } else if row.label.strip_prefix('a').is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())) {
        let base = accounts_dir().canonicalize().map_err(|e| format!("accounts dir: {e}"))?;
        let root = row.root.canonicalize().map_err(|e| format!("account dir: {e}"))?;
        if !root.starts_with(&base) || root == base {
            return Err(format!("refusing to delete {} (outside accounts dir)", root.display()));
        }
        std::fs::remove_dir_all(&root).map_err(|e| format!("remove {}: {e}", root.display()))?;
        Ok(format!("deleted account {} ({})", row.label, root.display()))
    } else {
        Err(format!("refusing to delete unknown label {:?}", row.label))
    }
}

fn blocking_client() -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .expect("http client")
}

fn fetch_usage(client: &reqwest::blocking::Client, acc: &Account) -> Result<Usage, String> {
    let resp = client
        .get(format!("{API2}/get_usage_summary"))
        .header("api-key", acc.api_key())
        .header("X-DeepAI-Code-Theos", LANE)
        .send()
        .map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("usage HTTP {}", resp.status()));
    }
    let v: Value = resp.json().map_err(|e| e.to_string())?;
    let mut usage = Usage {
        plan: v.get("plan").and_then(|x| x.as_str()).unwrap_or("").to_string(),
        is_pro: v.get("is_pro").and_then(|x| x.as_bool()).unwrap_or(acc.is_pro),
        credits: v.get("credits_remaining").and_then(|x| x.as_f64()).unwrap_or(0.0),
        balance: String::new(),
        granted: String::new(),
        refresh_at: String::new(),
    };
    // Theos balance: /deepai_code/theos is machine-gated
    // (X-DeepAI-Code-Machine = sha256(/etc/machine-id)).
    if let Ok(mid) = std::fs::read_to_string("/etc/machine-id") {
        let machine = hex(&Sha256::digest(mid.trim().as_bytes()));
        if let Ok(tr) = client
            .get(format!("{API2}/deepai_code/theos"))
            .header("api-key", acc.api_key())
            .header("X-DeepAI-Code-Theos", LANE)
            .header("X-DeepAI-Code-Machine", machine)
            .send()
        {
            if tr.status().is_success() {
                if let Ok(tv) = tr.json::<Value>() {
                    usage.balance = tv.get("balance").and_then(|x| x.as_str()).unwrap_or("").to_string();
                    usage.granted = tv.get("granted").and_then(|x| x.as_str()).unwrap_or("").to_string();
                    usage.refresh_at = tv.get("refresh_at").and_then(|x| x.as_str()).unwrap_or("").to_string();
                }
            }
        }
    }
    Ok(usage)
}

fn fetch_all(rows: &[(String, Option<Account>)]) -> FetchAll {
    let client = blocking_client();
    let mut out = Vec::new();
    for (label, acc) in rows {
        match acc {
            Some(a) => match fetch_usage(&client, a) {
                Ok(u) => out.push((label.clone(), Some(u), String::new())),
                Err(e) => out.push((label.clone(), None, e)),
            },
            None => out.push((label.clone(), None, String::new())),
        }
    }
    let health = client
        .get("http://127.0.0.1:8799/health")
        .send()
        .ok()
        .and_then(|r| r.json::<Value>().ok());
    let bridge_accounts = health.as_ref().and_then(|v| v.get("accounts").and_then(|x| x.as_u64()).map(|n| n as usize));
    let bridge_detail: Vec<(String, String, String, u64)> = health
        .as_ref()
        .and_then(|v| v.get("account_detail"))
        .and_then(|a| a.as_array())
        .map(|arr| {
            arr.iter()
                .map(|d| {
                    (
                        d.get("label").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                        d.get("state").and_then(|x| x.as_str()).unwrap_or("ok").to_string(),
                        d.get("until").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                        d.get("strikes").and_then(|x| x.as_u64()).unwrap_or(0),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let bridge_pin = health
        .as_ref()
        .and_then(|v| v.get("pin"))
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    FetchAll { rows: out, bridge_accounts, bridge_detail, bridge_pin }
}

fn accounts_dir() -> PathBuf {
    let base = std::env::var("DEEPAI_ACCOUNTS_DIR").unwrap_or_else(|_| {
        format!("{}/.local/share/deepai-accounts", std::env::var("HOME").unwrap_or_default())
    });
    PathBuf::from(base)
}

fn discover_rows() -> Vec<Row> {
    let dir = accounts_dir();
    let home = PathBuf::from(std::env::var("HOME").unwrap_or_default());
    let mut roots: Vec<(String, PathBuf, PathBuf)> = Vec::new(); // label, root, secret
    if let Ok(rd) = std::fs::read_dir(&dir) {
        let mut dirs: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
        dirs.sort();
        for d in dirs {
            let label = d.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            let secret = d.join("home/userdata/secrets/deepai-account.bin");
            roots.push((label, d, secret));
        }
    }
    let legacy_secret = home.join(".deepai-code/userdata/secrets/deepai-account.bin");
    if legacy_secret.exists() {
        roots.push(("default".into(), home.join(".deepai-code"), legacy_secret));
    }
    roots
        .into_iter()
        .map(|(label, root, secret_path)| {
            let account = if secret_path.exists() {
                accounts::load_one(&label, &secret_path).ok()
            } else {
                None
            };
            Row { label, root, secret_path, account, usage: None, error: String::new(), bstate: String::new(), buntil: String::new(), bstrikes: 0 }
        })
        .collect()
}

fn next_account_id(rows: &[Row]) -> String {
    let max_n = rows
        .iter()
        .filter_map(|r| r.label.strip_prefix('a').and_then(|n| n.parse::<u64>().ok()))
        .max()
        .unwrap_or(0);
    format!("a{}", max_n + 1)
}

fn rand_bytes(n: usize) -> Vec<u8> {
    let mut buf = vec![0u8; n];
    std::fs::File::open("/dev/urandom").expect("urandom").read_exact(&mut buf).expect("urandom read");
    buf
}

fn percent_decode(s: &str) -> String {
    let mut out = Vec::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(if b[i] == b'+' { b' ' } else { b[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn days_from_civil(y: i64, m: u64, d: u64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn iso_to_epoch(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || b[10] != b'T' {
        return None;
    }
    let y: i64 = s[0..4].parse().ok()?;
    let mo: u64 = s[5..7].parse().ok()?;
    let d: u64 = s[8..10].parse().ok()?;
    let hh: i64 = s[11..13].parse().ok()?;
    let mm: i64 = s[14..16].parse().ok()?;
    let ss: i64 = s[17..19].parse().ok()?;
    Some(days_from_civil(y, mo, d) * 86400 + hh * 3600 + mm * 60 + ss)
}

fn now_epoch() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn launch_gui(row: &Row) -> Result<u32, String> {
    if !Path::new(APP_BIN).exists() {
        return Err(format!("{APP_BIN} not found"));
    }
    let (home_dir, electron_dir) = if row.label == "default" {
        let home = std::env::var("HOME").unwrap_or_default();
        (row.root.clone(), PathBuf::from(format!("{home}/.config/deepai-code-v2")))
    } else {
        (row.root.join("home"), row.root.join("electron"))
    };
    std::fs::create_dir_all(&home_dir).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&electron_dir).map_err(|e| e.to_string())?;
    let log_path = row.root.join("app.log");
    let log = std::fs::OpenOptions::new()
        .create(true).append(true).open(&log_path).map_err(|e| e.to_string())?;
    let log_err = log.try_clone().map_err(|e| e.to_string())?;
    let mut cmd = Command::new(APP_BIN);
    cmd.arg(format!("--user-data-dir={}", electron_dir.display()))
        .env("DEEPAI_CODE_HOME", &home_dir)
        .env("T3CODE_HOME", &home_dir)
        .env("T3CODE_DESKTOP_USER_DATA_DIR", &electron_dir)
        .env("ELECTRON_OZONE_PLATFORM_HINT", "x11")
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err));
    if std::env::var_os("DISPLAY").is_none() {
        cmd.env("DISPLAY", ":0");
    }
    if std::env::var_os("XAUTHORITY").is_none() {
        let uid = std::env::var("UID").unwrap_or_else(|_| libc_getuid().to_string());
        if true {
            let dir = format!("/run/user/{uid}");
            if let Ok(rd) = std::fs::read_dir(&dir) {
                let mut cands: Vec<PathBuf> = rd
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.file_name().map(|n| n.to_string_lossy().starts_with("xauth_")).unwrap_or(false))
                    .collect();
                if let Some(p) = cands.pop() {
                    cmd.env("XAUTHORITY", p);
                }
            }
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let child = cmd.spawn().map_err(|e| format!("spawn: {e}"))?;
    Ok(child.id())
}

fn libc_getuid() -> u32 {
    // UID env is set by login shells; fallback via /proc/self status.
    if let Ok(s) = std::fs::read_to_string("/proc/self/status") {
        for line in s.lines() {
            if let Some(rest) = line.strip_prefix("Uid:") {
                if let Some(first) = rest.split_whitespace().next() {
                    return first.parse().unwrap_or(1000);
                }
            }
        }
    }
    1000
}

struct LoginDone {
    label: String,
    result: Result<String, String>,
}

fn login_thread(label: String, secret_path: PathBuf, tx: mpsc::Sender<LoginDone>) {
    let result = (|| -> Result<String, String> {
        let verifier = URL_SAFE_NO_PAD.encode(rand_bytes(48));
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let state = hex(&rand_bytes(16));
        let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| format!("bind callback: {e}"))?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        let url = format!(
            "{SIGNIN_ORIGIN}/deepai_code/desktop_auth/?state={state}&port={port}&code_challenge={challenge}&code_challenge_method=S256"
        );
        Command::new("xdg-open").arg(&url).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
            .spawn().map_err(|e| format!("open browser: {e}"))?;
        listener.set_nonblocking(true).map_err(|e| e.to_string())?;
        let deadline = SystemTime::now() + Duration::from_secs(600);
        let mut code: Option<String> = None;
        while SystemTime::now() < deadline {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                    let mut buf = [0u8; 8192];
                    let n = stream.read(&mut buf).map_err(|e| e.to_string())?;
                    let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\nDeepAI sign-in complete. You can close this tab.",
                    );
                    let query = req.split_whitespace().nth(1).and_then(|p| p.split('?').nth(1)).unwrap_or("");
                    let mut got_state = String::new();
                    for pair in query.split('&') {
                        if let Some((k, v)) = pair.split_once('=') {
                            match k {
                                "code" => code = Some(percent_decode(v)),
                                "state" => got_state = percent_decode(v),
                                _ => {}
                            }
                        }
                    }
                    if got_state != state {
                        return Err("sign-in state mismatch".into());
                    }
                    break;
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(200));
                }
                Err(e) => return Err(format!("callback accept: {e}")),
            }
        }
        let code = code.ok_or("sign-in timed out waiting for browser".to_string())?;
        let client = blocking_client();
        let body = serde_json::json!({"code": code, "code_verifier": verifier});
        let mut resp = client
            .post(format!("{API2}/deepai_code/desktop_auth/exchange/v2/"))
            .json(&body)
            .send()
            .map_err(|e| e.to_string())?;
        if resp.status().as_u16() == 404 {
            resp = client
                .post(format!("{API2}/deepai_code/desktop_auth/exchange/"))
                .json(&body)
                .send()
                .map_err(|e| e.to_string())?;
        }
        if !resp.status().is_success() {
            return Err(format!("code exchange HTTP {}", resp.status()));
        }
        let d: Value = resp.json().map_err(|e| e.to_string())?;
        let api_key = d.get("api_key").and_then(|v| v.as_str()).filter(|s| !s.is_empty())
            .ok_or("exchange response missing api_key".to_string())?.to_string();
        let username = ["username", "name", "email"]
            .iter()
            .find_map(|k| d.get(*k).and_then(|v| v.as_str()))
            .unwrap_or("")
            .to_string();
        let is_pro = d.get("is_pro").and_then(|v| v.as_bool()).unwrap_or(false);
        let mut plain = serde_json::json!({"apiKey": api_key, "username": username, "isPro": is_pro});
        if let (Some(tok), Some(exp)) = (
            d.get("connect_token").and_then(|v| v.as_str()),
            d.get("connect_expires_at").and_then(|v| v.as_str()),
        ) {
            plain["connect"] = serde_json::json!({"token": tok, "expiresAt": exp});
        }
        accounts::write_das1(&secret_path, &plain.to_string()).map_err(|e| format!("{e:#}"))?;
        Ok(format!("signed in as {}", if plain["username"].as_str().unwrap_or("").is_empty() { label.clone() } else { plain["username"].as_str().unwrap().to_string() }))
    })();
    let _ = tx.send(LoginDone { label, result });
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

struct AccountsApp {
    rows: Vec<Row>,
    selected: usize,
    message: String,
    fetch_rx: Option<mpsc::Receiver<FetchAll>>,
    login_rx: Option<mpsc::Receiver<LoginDone>>,
    login_label: Option<String>,
    bridge_accounts: Option<usize>,
    pinned: Option<String>,
    confirm_delete: Option<(String, Instant)>,
}

impl AccountsApp {
    fn new() -> Self {
        let mut app = AccountsApp {
            rows: discover_rows(),
            selected: 0,
            message: "ready".into(),
            fetch_rx: None,
            login_rx: None,
            login_label: None,
            bridge_accounts: None,
            pinned: None,
            confirm_delete: None,
        };
        app.start_fetch();
        app
    }

    fn refresh_rows(&mut self) {
        let sel_label = self.rows.get(self.selected).map(|r| r.label.clone());
        let mut fresh = discover_rows();
        for r in &mut fresh {
            if let Some(old) = self.rows.iter().find(|o| o.label == r.label) {
                r.usage = old.usage.clone();
                r.error = old.error.clone();
                r.bstate = old.bstate.clone();
                r.buntil = old.buntil.clone();
                r.bstrikes = old.bstrikes;
            }
        }
        self.rows = fresh;
        if let Some(l) = sel_label {
            if let Some(i) = self.rows.iter().position(|r| r.label == l) {
                self.selected = i;
            }
        }
        if self.selected >= self.rows.len() && !self.rows.is_empty() {
            self.selected = self.rows.len() - 1;
        }
    }

    fn row_inputs(&self) -> Vec<(String, Option<Account>)> {
        self.rows.iter().map(|r| (r.label.clone(), r.account.clone())).collect()
    }

    fn start_fetch(&mut self) {
        if self.fetch_rx.is_some() {
            return;
        }
        let inputs = self.row_inputs();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(fetch_all(&inputs));
        });
        self.fetch_rx = Some(rx);
        self.message = "fetching account status…".into();
    }

    fn poll_fetch(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.fetch_rx else { return };
        match rx.try_recv() {
            Ok(done) => {
                for (label, usage, err) in &done.rows {
                    if let Some(row) = self.rows.iter_mut().find(|r| &r.label == label) {
                        row.usage = usage.clone();
                        row.error = err.clone();
                    }
                }
                for (label, state, until, strikes) in &done.bridge_detail {
                    if let Some(row) = self.rows.iter_mut().find(|r| &r.label == label) {
                        row.bstate = state.clone();
                        row.buntil = until.clone();
                        row.bstrikes = *strikes;
                    }
                }
                self.bridge_accounts = done.bridge_accounts;
                self.pinned = done.bridge_pin.clone();
                self.fetch_rx = None;
                self.message = format!("refreshed · {} accounts known to bridge", done.bridge_accounts.map(|n| n.to_string()).unwrap_or_else(|| "-".into()));
            }
            Err(mpsc::TryRecvError::Empty) => ctx.request_repaint_after(Duration::from_millis(120)),
            Err(mpsc::TryRecvError::Disconnected) => {
                self.fetch_rx = None;
                self.message = "status fetch failed".into();
            }
        }
    }

    fn spawn_login(&mut self, label: String, secret_path: PathBuf) {
        if self.login_rx.is_some() {
            self.message = "sign-in already in progress — finish it in the browser".into();
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.login_rx = Some(rx);
        self.login_label = Some(label.clone());
        std::thread::spawn(move || login_thread(label, secret_path, tx));
    }

    fn start_login(&mut self) {
        if self.login_rx.is_some() {
            self.message = "sign-in already in progress — finish it in the browser".into();
            return;
        }
        let label = next_account_id(&self.rows);
        let root = accounts_dir().join(&label);
        let secret_path = root.join("home/userdata/secrets/deepai-account.bin");
        if let Err(e) = std::fs::create_dir_all(root.join("home")) {
            self.message = format!("create account dir: {e}");
            return;
        }
        self.spawn_login(label.clone(), secret_path);
        self.refresh_rows();
        self.message = format!("signing in {label}: browser opened — approve there, waiting for callback…");
    }

    fn start_relogin(&mut self) {
        let Some(row) = self.rows.get(self.selected).cloned() else { return };
        if self.login_rx.is_some() {
            self.message = "sign-in already in progress — finish it in the browser".into();
            return;
        }
        let label = row.label.clone();
        self.spawn_login(label.clone(), row.secret_path.clone());
        self.message = format!("re-signing in {label}: browser opened — approve there, waiting for callback…");
    }

    fn toggle_pin(&mut self) {
        let Some(row) = self.rows.get(self.selected).cloned() else { return };
        let target = if self.pinned.as_deref() == Some(row.label.as_str()) { None } else { Some(row.label.clone()) };
        match write_pin(target.as_deref()) {
            Ok(()) => {
                let msg = match &target {
                    Some(l) => format!("pinned {l} (tried first among healthy accounts)"),
                    None => "pin cleared".to_string(),
                };
                self.pinned = target;
                self.restart_bridges();
                self.message = format!("{msg} · bridges restarted");
                self.start_fetch();
            }
            Err(e) => self.message = format!("pin failed: {e}"),
        }
    }

    fn clear_marks(&mut self) {
        let Some(row) = self.rows.get(self.selected).cloned() else { return };
        match clear_health(&row.label) {
            Ok(true) => {
                self.restart_bridges();
                self.message = format!("cleared quota/overload marks for {} · bridges restarted", row.label);
                self.start_fetch();
            }
            Ok(false) => self.message = format!("{} has no marks to clear", row.label),
            Err(e) => self.message = format!("clear marks failed: {e}"),
        }
    }

    fn delete_selected(&mut self) {
        let Some(row) = self.rows.get(self.selected).cloned() else { return };
        match delete_account(&row) {
            Ok(msg) => {
                self.confirm_delete = None;
                if self.pinned.as_deref() == Some(row.label.as_str()) {
                    let _ = write_pin(None);
                    self.pinned = None;
                }
                self.refresh_rows();
                self.restart_bridges();
                self.message = format!("{msg} · bridges restarted");
                self.start_fetch();
            }
            Err(e) => self.message = format!("delete failed: {e}"),
        }
    }

    fn poll_login(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.login_rx else { return };
        match rx.try_recv() {
            Ok(done) => {
                self.login_rx = None;
                self.login_label = None;
                match done.result {
                    Ok(msg) => {
                        self.message = format!("{msg} · restarting bridges to load it…");
                        self.refresh_rows();
                        self.restart_bridges();
                        self.start_fetch();
                    }
                    Err(e) => self.message = format!("sign-in failed for {}: {e}", done.label),
                }
            }
            Err(mpsc::TryRecvError::Empty) => ctx.request_repaint_after(Duration::from_millis(250)),
            Err(mpsc::TryRecvError::Disconnected) => {
                self.login_rx = None;
                self.login_label = None;
            }
        }
    }

    fn restart_bridges(&mut self) {
        match Command::new("systemctl")
            .args(["--user", "restart", "deepai-transport.service", "deepai-tool-proxy.service"])
            .status()
        {
            Ok(s) if s.success() => self.message = "bridge services restarted".into(),
            Ok(s) => self.message = format!("bridge restart exit {s}"),
            Err(e) => self.message = format!("bridge restart: {e}"),
        }
    }
}

impl eframe::App for AccountsApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll_fetch(&ctx);
        self.poll_login(&ctx);

        egui::Panel::top("header").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.heading("DeepAI Accounts");
                let bridge_text = match self.bridge_accounts {
                    Some(n) => format!(
                        "bridge: {n} accounts loaded · pin: {}",
                        self.pinned.as_deref().unwrap_or("-")
                    ),
                    None => "bridge: unknown".to_string(),
                };
                ui.label(bridge_text);
                if self.login_rx.is_some() {
                    ui.spinner();
                    ui.label(format!("waiting for sign-in ({})…", self.login_label.clone().unwrap_or_default()));
                }
            });
            ui.horizontal(|ui| {
                if ui.button("Refresh").clicked() {
                    self.refresh_rows();
                    self.start_fetch();
                }
                if ui.button("Login new account").clicked() {
                    self.start_login();
                }
                let can_open = !self.rows.is_empty();
                if ui.add_enabled(can_open, egui::Button::new("Open in DeepAI Code")).clicked() {
                    let row = self.rows[self.selected].clone();
                    match launch_gui(&row) {
                        Ok(pid) => self.message = format!("launched DeepAI Code for {} (pid {pid})", row.label),
                        Err(e) => self.message = format!("launch failed: {e}"),
                    }
                }
                if ui.button("Restart bridge services").clicked() {
                    self.restart_bridges();
                    self.start_fetch();
                }
            });
            ui.horizontal(|ui| {
                let sel = self.rows.get(self.selected).cloned();
                let Some(sel) = sel else { return };
                let is_pinned = self.pinned.as_deref() == Some(sel.label.as_str());
                if ui.button(if is_pinned { "Unpin selected" } else { "Pin selected" }).clicked() {
                    self.toggle_pin();
                }
                if ui.button("Clear marks (quota/overload)").clicked() {
                    self.clear_marks();
                }
                if ui.add_enabled(self.login_rx.is_none(), egui::Button::new("Re-login selected")).clicked() {
                    self.start_relogin();
                }
                let confirming = self
                    .confirm_delete
                    .as_ref()
                    .map(|(l, t)| l == &sel.label && t.elapsed() < Duration::from_secs(10))
                    .unwrap_or(false);
                if confirming {
                    let btn = egui::Button::new(
                        egui::RichText::new(format!("Confirm PERMANENT delete {}?", sel.label))
                            .color(egui::Color32::from_rgb(255, 90, 90)),
                    );
                    if ui.add(btn).clicked() {
                        self.delete_selected();
                    }
                    if ui.button("Cancel").clicked() {
                        self.confirm_delete = None;
                    }
                } else if ui.button("Delete selected…").clicked() {
                    self.confirm_delete = Some((sel.label.clone(), Instant::now()));
                    self.message = format!(
                        "delete {} permanently? Click “Confirm PERMANENT delete” within 10s. Bridges restart after.",
                        sel.label
                    );
                }
            });
        });

        egui::Panel::bottom("footer").show(ui, |ui| {
            ui.label(&self.message);
        });

        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                if self.rows.is_empty() {
                    ui.label("No accounts yet — press “Login new account”.");
                    return;
                }
                for (i, row) in self.rows.clone().iter().enumerate() {
                    let user = row.account.as_ref().map(|a| a.username.clone()).unwrap_or_default();
                    let label_disp = if self.pinned.as_deref() == Some(row.label.as_str()) {
                        format!("{}*", row.label)
                    } else {
                        row.label.clone()
                    };
                    let text = format!(
                        "{} {:<10} {:<20} {}",
                        if i == self.selected { "▸" } else { " " },
                        label_disp,
                        if user.is_empty() { "-".to_string() } else { user },
                        row.state_text()
                    );
                    let mut rt = egui::RichText::new(text).monospace();
                    if let Some(c) = row.state_color() {
                        rt = rt.color(c);
                    }
                    let resp = ui.selectable_label(i == self.selected, rt);
                    if resp.clicked() {
                        if self.selected != i {
                            self.confirm_delete = None;
                        }
                        self.selected = i;
                    }
                }
            });

            ui.separator();
            if let Some(row) = self.rows.get(self.selected).cloned() {
                ui.label(egui::RichText::new(format!("account: {}", row.label)).strong());
                match &row.account {
                    Some(acc) => {
                        let expiry = if acc.connect_expires.is_empty() {
                            "-".to_string()
                        } else if let Some(ts) = iso_to_epoch(&acc.connect_expires) {
                            let left = ts - now_epoch();
                            if left < 0 {
                                format!("{} (expired)", acc.connect_expires)
                            } else {
                                format!("{} ({}d left)", acc.connect_expires, left / 86400)
                            }
                        } else {
                            acc.connect_expires.clone()
                        };
                        let usage_line = match (&row.usage, &row.error) {
                            (Some(u), _) => format!("plan={} pro={} credits={:.2}", u.plan, u.is_pro, u.credits),
                            (None, e) if !e.is_empty() => format!("usage error: {e}"),
                            _ => "usage not fetched yet (Refresh)".to_string(),
                        };
                        let (bal, granted, refresh) = match &row.usage {
                            Some(u) if !u.balance.is_empty() => (u.balance.clone(), u.granted.clone(), u.refresh_at.clone()),
                            _ => ("-".to_string(), "-".to_string(), "-".to_string()),
                        };
                        let pin_prefix = if self.pinned.as_deref() == Some(row.label.as_str()) { "PINNED · " } else { "" };
                        let bridge_line = match row.bstate.as_str() {
                            "" | "ok" => "ok".to_string(),
                            "quota" => format!("QUOTA until {} (strikes {})", row.buntil, row.bstrikes),
                            "overload" => format!("OVERLOAD x{} until {}", row.bstrikes, row.buntil),
                            "error" => "error (see status)".to_string(),
                            s => s.to_string(),
                        };
                        let bridge_line = format!("{pin_prefix}{bridge_line}");
                        ui.monospace(format!(
                            "username     {}\nplan         {}\ntheos bal    {} / {} granted\ntheos ref    {}\nbridge       {}\napi key      set ({} chars)\nconnect exp  {}\nhome         {}\nsecret       {}",
                            if acc.username.is_empty() { "-" } else { &acc.username },
                            usage_line,
                            bal,
                            granted,
                            if refresh.is_empty() { "-".to_string() } else { refresh },
                            bridge_line,
                            acc.api_key().len(),
                            expiry,
                            row.root.display(),
                            row.secret_path.display()
                        ));
                    }
                    None => {
                        ui.monospace(format!(
                            "no secret yet — login pending.\nhome        {}",
                            row.root.display()
                        ));
                    }
                }
            }
        });
    }
}

fn snapshot() {
    let rows = discover_rows();
    let inputs: Vec<(String, Option<Account>)> = rows.iter().map(|r| (r.label.clone(), r.account.clone())).collect();
    let done = fetch_all(&inputs);
    for row in &rows {
        let (usage, err) = done
            .rows
            .iter()
            .find(|(l, _, _)| l == &row.label)
            .map(|(_, u, e)| (u.clone(), e.clone()))
            .unwrap_or_default();
        let user = row.account.as_ref().map(|a| a.username.as_str()).unwrap_or("-");
        let plan = usage.as_ref().map(|u| u.plan.clone()).unwrap_or_default();
        let bal = usage.as_ref().map(|u| u.balance.clone()).unwrap_or_default();
        let granted = usage.as_ref().map(|u| u.granted.clone()).unwrap_or_default();
        let credits = usage.as_ref().map(|u| u.credits).unwrap_or(0.0);
        let bdetail = done.bridge_detail.iter().find(|(l, _, _, _)| l == &row.label);
        let bstate = match bdetail {
            Some((_, s, until, strikes)) if s == "quota" => format!("QUOTA until {} x{}", until, strikes),
            Some((_, s, until, strikes)) if s == "overload" => format!("OVERLOAD x{} until {}", strikes, until),
            Some((_, s, _, _)) if s == "error" => "bridge-error".to_string(),
            Some(_) => "bridge-ok".to_string(),
            None if done.bridge_accounts.is_some() => "-".to_string(),
            None => "bridge-down".to_string(),
        };
        let bal_disp = if bal.is_empty() { format!("{:.2}cr", credits) } else { format!("bal={} granted={}", bal, granted) };
        let label_disp = if done.bridge_pin.as_deref() == Some(row.label.as_str()) {
            format!("{}*", row.label)
        } else {
            row.label.clone()
        };
        println!(
            "{:<10} {:<20} {:<10} {:<28} {:<38} {}",
            label_disp,
            if user.is_empty() { "-" } else { user },
            if plan.is_empty() { "-" } else { &plan },
            bal_disp,
            bstate,
            if row.account.is_none() { "no-secret".to_string() } else if err.is_empty() { "ok".into() } else { err.chars().take(60).collect() }
        );
    }
    println!("bridge accounts: {}", done.bridge_accounts.map(|n| n.to_string()).unwrap_or_else(|| "-".into()));
    println!("pin: {}", done.bridge_pin.as_deref().unwrap_or("-"));
}

fn cli_crud(args: &[String]) -> Option<i32> {
    let flag = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1));
    if let Some(label) = flag("--delete") {
        let rows = discover_rows();
        return match rows.iter().find(|r| &r.label == label) {
            Some(row) => match delete_account(row) {
                Ok(msg) => {
                    println!("{msg} (restart bridge services to unload it)");
                    Some(0)
                }
                Err(e) => {
                    eprintln!("delete failed: {e}");
                    Some(1)
                }
            },
            None => {
                eprintln!("unknown account {label}");
                Some(1)
            }
        };
    }
    if let Some(label) = flag("--clear-health") {
        return match clear_health(label) {
            Ok(true) => {
                println!("cleared marks for {label} (restart bridge services to apply)");
                Some(0)
            }
            Ok(false) => {
                println!("{label} has no marks");
                Some(0)
            }
            Err(e) => {
                eprintln!("clear-health failed: {e}");
                Some(1)
            }
        };
    }
    if let Some(label) = flag("--pin") {
        return match write_pin(Some(label)) {
            Ok(()) => {
                println!("pinned {label} (restart bridge services to apply)");
                Some(0)
            }
            Err(e) => {
                eprintln!("pin failed: {e}");
                Some(1)
            }
        };
    }
    if args.iter().any(|a| a == "--unpin") {
        return match write_pin(None) {
            Ok(()) => {
                println!("pin cleared (restart bridge services to apply)");
                Some(0)
            }
            Err(e) => {
                eprintln!("unpin failed: {e}");
                Some(1)
            }
        };
    }
    None
}

fn main() -> eframe::Result<()> {
    let argv: Vec<String> = std::env::args().collect();
    if let Some(code) = cli_crud(&argv) {
        std::process::exit(code);
    }
    if argv.iter().any(|a| a == "--snapshot") {
        snapshot();
        return Ok(());
    }
    // Embedded window/taskbar icon: 256x256 RGBA generated by assets/generate_icon.py
    const ICON_RGBA: &[u8] = include_bytes!("../../assets/deepai-accounts.rgba");
    let mut viewport = egui::ViewportBuilder::default().with_inner_size([880.0, 560.0]).with_title("DeepAI Accounts");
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
        "DeepAI Accounts",
        options,
        Box::new(|_cc| Ok(Box::new(AccountsApp::new()))),
    )
}
