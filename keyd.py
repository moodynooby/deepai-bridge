#!/usr/bin/env python3
"""keyd - starts the DeepAI Code app on demand and discovers its tool key.

Each account gets its own isolated Electron profile (DEEPAI_CODE_HOME +
--user-data-dir) and its own on-demand app instance. Only the account selected
for a request is started; quota failures are recorded per account+model and the
next account is used on the following attempt.

Endpoints (127.0.0.1:8797):
  GET  /health        -> {"ok":bool,"app_pid":int|null,"idle":int}
  GET  /accounts      -> per-account status and active quota marks
  GET  /token[?wait=N&model=ID&exclude=a1,a2&account=a1&refresh=1]
  GET  /launch[?account=ID]
  POST /quota         -> {"account","model","action":"mark"|"clear","message"}
  POST /overload      -> same body; account marked empty >=24h (heavy load)
  GET  /models        -> catalog models usable by at least one live account
  GET  /accounts      -> status; TUI: deepai-accounts
"""
import ctypes
import datetime
import glob
import hashlib
import json
import os
import re
import signal
import socket
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import urlsplit, parse_qs

HOME = os.path.expanduser("~")
CACHE = os.path.join(HOME, ".cache/deepai-transport")
LOG = os.path.join(CACHE, "keyd.log")
ACCOUNTS_DIR = os.path.expanduser(
    os.environ.get("DEEPAI_ACCOUNTS_DIR", "~/.local/share/deepai-accounts"))
REGISTRY = os.path.join(CACHE, "accounts.json")
QUOTA_FILE = os.path.join(CACHE, "quota.json")
OVERLOAD_FILE = os.path.join(CACHE, "overload.json")
OVERLOAD_SECONDS = int(os.environ.get("DEEPAI_OVERLOAD_SECONDS", "86400"))
QUOTA_MIN_SECONDS = int(os.environ.get("DEEPAI_QUOTA_MIN_SECONDS", "86400"))
OVERLOAD_WORDS = ("overload", "heavy load", "at capacity", "no capacity",
                  "capacity exceeded", "servers are busy", "server is busy",
                  "high demand", "temporarily unavailable", "try again later")
LEGACY_HOME = os.path.join(HOME, ".deepai-code")
LEGACY_ELECTRON = os.path.join(HOME, ".config/deepai-code-v2")
APP_CANDIDATES = [
    os.environ.get("DEEPAI_APP_BIN", ""),
    "/opt/DeepAI Code/deepai-code",
    os.path.join(HOME, "Applications/DeepAI Code"),
]
VALIDATE_MODELS = ["deepseek-v4.1-flash", "minimax-m3"]
UNAVAILABLE_MODELS = {"gpt-6.2-astra"}
IDLE_SECONDS = int(os.environ.get("DEEPAI_IDLE_SECONDS", "600"))
MAX_WAIT = 300
HEX64 = re.compile(rb"(?<![0-9a-fA-F])[0-9a-f]{64}(?![0-9a-fA-F])")
BEARER = re.compile(rb"Bearer ([A-Za-z0-9._~+/=-]{16,200})")
BEARER16 = re.compile(rb"(?:B\x00e\x00a\x00r\x00e\x00r\x00 \x00)((?:[A-Za-z0-9._~+/=-]\x00){16,200})")
CHUNK = 1 << 20
ACCOUNT_ID = re.compile(r"^[a-z0-9][a-z0-9_-]{0,31}$")

_spawn_lock = threading.Lock()
_cap_lock = threading.Lock()
_registry_lock = threading.Lock()
_quota_lock = threading.Lock()
_cdp = os.path.join(os.path.dirname(os.path.abspath(__file__)), "cdp.py")
WARMUP = os.environ.get("DEEPAI_WARMUP", "1") != "0"
ADOPT_FOREIGN = os.environ.get("DEEPAI_ADOPT_FOREIGN", "1") != "0"
WARMUP_TEXT = os.environ.get("DEEPAI_WARMUP_TEXT", "Reply with one word: OK")
TOKEN_TTL = int(os.environ.get("DEEPAI_TOKEN_TTL", "45"))
GLOBAL_INSTANCE = os.environ.get("DEEPAI_GLOBAL_INSTANCE", "deepai")
GLOBAL_MODEL = os.environ.get("DEEPAI_GLOBAL_MODEL", "deepai/gpt-6-luna")
MANAGED_LEGACY = [
    os.path.join(HOME, ".deepai-code/userdata/deepai/opencode/opencode.json"),
    os.path.join(HOME, "Applications/DeepAI Code.home/.deepai-code/userdata/deepai/opencode/opencode.json"),
]
CAP_TTL = int(os.environ.get("DEEPAI_SCOPE_TTL", "600"))
_preferred = [None]


ACCOUNTS = {}
_quota = {}
_overload = {}
_cap_union = {"written": None}

_libc = ctypes.CDLL("libc.so.6", use_errno=True)
_libc.process_vm_readv.restype = ctypes.c_ssize_t
_libc.process_vm_readv.argtypes = [ctypes.c_int, ctypes.c_void_p, ctypes.c_ulong,
                                   ctypes.c_void_p, ctypes.c_ulong, ctypes.c_ulong]


class _IOVec(ctypes.Structure):
    _fields_ = [("base", ctypes.c_void_p), ("len", ctypes.c_size_t)]


def log(msg):
    try:
        os.makedirs(CACHE, exist_ok=True)
        with open(LOG, "a") as f:
            f.write("%s %s\n" % (time.strftime("%Y-%m-%dT%H:%M:%S"), msg))
    except Exception:
        pass


# ---------------------------------------------------------------- accounts

class Account:
    def __init__(self, account_id, cdp_port):
        self.id = account_id
        self.cdp_port = int(cdp_port)
        if account_id == "default":
            self.home = LEGACY_HOME
            self.electron = LEGACY_ELECTRON
            self.cache_dir = CACHE
        else:
            base = os.path.join(ACCOUNTS_DIR, account_id)
            self.home = os.path.join(base, "home")
            self.electron = os.path.join(base, "electron")
            self.cache_dir = os.path.join(CACHE, "accounts", account_id)
        self.state_path = os.path.join(self.cache_dir, "keyd_state.json")
        self.app_log = os.path.join(self.cache_dir, "app.log")
        self.cap_log = os.path.join(self.cache_dir, "captured_keys.log")
        self.capable_path = os.path.join(CACHE, "capable.json")
        self.app = {"proc": None, "bin": None, "started": 0.0}
        self.cache = {"token": None, "url": None, "pid": None, "ts": 0.0,
                      "validated": 0.0}
        self.warm = {"ts": 0.0, "busy": False}
        self.act = {"inflight": 0, "last_touch": time.time()}
        self.scan = {"running": False}
        self.cap = {"token": None, "models": None, "ts": 0.0}
        self.last_error = None
        self.last_used = 0.0
        self.quota_hits = 0
        self.overload_hits = 0
        self.username = None
        self._identity_mtime = 0.0

    def ensure_dirs(self):
        for d in (self.home, self.electron, self.cache_dir):
            os.makedirs(d, exist_ok=True)


def _valid_account_id(account_id):
    return bool(account_id and ACCOUNT_ID.match(account_id))


def _save_registry():
    try:
        os.makedirs(CACHE, exist_ok=True)
        order = [a for a in ACCOUNTS if a != "default"]
        ports = {a: acc.cdp_port for a, acc in ACCOUNTS.items() if a != "default"}
        tmp = REGISTRY + ".tmp"
        data = {"order": order, "cdp_ports": ports,
                "usernames": {a: acc.username for a, acc in ACCOUNTS.items()
                              if acc.username}}
        if _preferred[0]:
            data["preferred"] = _preferred[0]
        with open(tmp, "w") as f:
            json.dump(data, f, indent=2)
        os.replace(tmp, REGISTRY)
    except Exception as e:
        log("registry write failed: %s" % e)


def set_preferred(account_id):
    _preferred[0] = account_id if account_id in ACCOUNTS else None
    _save_registry()
    log("preferred account=%s" % (_preferred[0] or "(none)"))
    return _preferred[0]


def _next_cdp_port():
    used = {acc.cdp_port for acc in ACCOUNTS.values()} | {9222}
    port = 9230
    while port in used:
        port += 1
    return port


def add_account(account_id):
    """Register an account profile (and create its isolated dirs)."""
    if not _valid_account_id(account_id):
        raise ValueError("account id must match [a-z0-9][a-z0-9_-]{0,31}")
    with _registry_lock:
        if account_id in ACCOUNTS:
            return ACCOUNTS[account_id]
        acc = Account(account_id, _next_cdp_port())
        acc.ensure_dirs()
        ACCOUNTS[account_id] = acc
        _save_registry()
        log("added account %s home=%s cdp=%d"
            % (account_id, acc.home, acc.cdp_port))
        return acc


def _init_accounts():
    os.makedirs(CACHE, exist_ok=True)
    order, ports, usernames = [], {}, {}
    _preferred[0] = None
    try:
        with open(REGISTRY) as f:
            cfg = json.load(f)
        order = [a for a in cfg.get("order", []) if _valid_account_id(a) and a != "default"]
        ports = cfg.get("cdp_ports") or {}
        usernames = cfg.get("usernames") or {}
        pref = cfg.get("preferred")
        if pref in ("default",) or _valid_account_id(pref):
            _preferred[0] = pref
    except Exception:
        pass
    present = []
    try:
        present = sorted(d for d in os.listdir(ACCOUNTS_DIR)
                         if _valid_account_id(d) and os.path.isdir(os.path.join(ACCOUNTS_DIR, d)))
    except Exception:
        pass
    for a in present:
        if a != "default" and a not in order:
            order.append(a)
    ACC_REG = Account("default", 9222)
    ACCOUNTS["default"] = ACC_REG
    used = {9222}
    for aid in order:
        port = ports.get(aid)
        if not isinstance(port, int) or port in used:
            port = 9230
            while port in used:
                port += 1
        used.add(port)
        ACCOUNTS[aid] = Account(aid, port)
    for aid, acc in ACCOUNTS.items():
        saved = usernames.get(aid)
        if isinstance(saved, str) and saved:
            acc.username = saved
    for acc in ACCOUNTS.values():
        _refresh_identity(acc)
    _save_registry()


_AESGCM = None
_warmup_lock = threading.Lock()


def _refresh_identity(acc):
    """Username from the account's DAS1 secret (fixed-key AES-256-GCM,
    see app secretSeal). Whitelist: username only — never apiKey/token.
    Persisted permanently in the registry (accounts.json usernames);
    a stored name survives later decrypt failures (DAS2/DAS3, rotation)."""
    global _AESGCM
    path = os.path.join(acc.home, "userdata", "secrets", "deepai-account.bin")
    try:
        mtime = os.stat(path).st_mtime
    except Exception:
        return acc.username
    if mtime == acc._identity_mtime:
        return acc.username
    acc._identity_mtime = mtime
    try:
        with open(path, "rb") as f:
            data = f.read()
        if len(data) < 32 or data[:4] != b"DAS1":
            return acc.username
        if _AESGCM is None:
            from cryptography.hazmat.primitives.ciphers.aead import AESGCM
            _AESGCM = AESGCM
        key = hashlib.sha256(b"deepai-code saved secret v1").digest()
        pt = _AESGCM(key).decrypt(data[4:16], data[32:] + data[16:32], None)
        username = json.loads(pt).get("username")
        if isinstance(username, str) and username and username != acc.username:
            acc.username = username
            log("[%s] username=%s (saved permanently)" % (acc.id, username))
            _save_registry()
    except Exception:
        pass
    return acc.username


def _quota_load():
    try:
        with open(QUOTA_FILE) as f:
            data = json.load(f)
        if isinstance(data, dict):
            _quota.clear()
            _quota.update(data)
    except Exception:
        pass


def _quota_save():
    try:
        os.makedirs(CACHE, exist_ok=True)
        tmp = QUOTA_FILE + ".tmp"
        with open(tmp, "w") as f:
            json.dump(_quota, f, indent=2)
        os.chmod(tmp, 0o600)
        os.replace(tmp, QUOTA_FILE)
    except Exception as e:
        log("quota write failed: %s" % e)


def _quota_reset(message, now):
    text = message or ""
    m = re.search(
        r"(\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}(?::\d{2})?(?:\.\d+)?(?:Z|[+-]\d{2}:?\d{2})?)",
        text)
    if m:
        raw = m.group(1).replace("Z", "+00:00")
        try:
            dt = datetime.datetime.fromisoformat(raw.replace(" ", "T"))
            if dt.tzinfo is None:
                dt = dt.astimezone()
            ts = dt.timestamp()
            if ts > now:
                return ts + 5
        except Exception:
            pass
    m = re.search(
        r"(?:try again at|resets? at|available at|until)\s+"
        r"(\d{1,2}):(\d{2})(?::(\d{2}))?\s*([ap]m)?",
        text, re.I)
    if m:
        try:
            hour, minute = int(m.group(1)), int(m.group(2))
            sec = int(m.group(3) or 0)
            ampm = (m.group(4) or "").lower()
            if ampm == "pm" and hour < 12:
                hour += 12
            elif ampm == "am" and hour == 12:
                hour = 0
            if 0 <= hour < 24 and 0 <= minute < 60:
                local = datetime.datetime.now().astimezone()
                target = local.replace(hour=hour, minute=minute, second=sec,
                                       microsecond=0)
                if target.timestamp() <= now:
                    target += datetime.timedelta(days=1)
                return target.timestamp() + 5
        except Exception:
            pass
    local = datetime.datetime.now().astimezone()
    nxt = local.replace(hour=0, minute=0, second=0, microsecond=0) + datetime.timedelta(days=1)
    return nxt.timestamp() + 60


def quota_mark(account_id, model, message=""):
    now = time.time()
    # Account is empty (Theos spent): bench the whole account for at least
    # QUOTA_MIN_SECONDS, longer only if upstream names a later reset.
    until = max(_quota_reset(message, now), now + QUOTA_MIN_SECONDS)
    key = "*"
    with _quota_lock:
        _quota.setdefault(account_id, {})[key] = {
            "until": until, "at": now, "message": (message or "")[:300]}
        _quota_save()
    acc = ACCOUNTS.get(account_id)
    if acc is not None:
        acc.last_error = "quota: %s" % (message or "")[:200]
        acc.quota_hits += 1
    log("quota account=%s model=%s until=%s msg=%s"
        % (account_id, key, time.strftime("%Y-%m-%dT%H:%M:%S", time.localtime(until)),
           (message or "")[:160]))
    if acc is not None:
        _stop_account_app(acc, "empty (quota)")


def quota_clear(account_id, model=None):
    with _quota_lock:
        if model is None:
            _quota.pop(account_id, None)
        else:
            _quota.get(account_id, {}).pop(model or "*", None)
            _quota.get(account_id, {}).pop("*", None)  # whole-account mark
            if not _quota.get(account_id):
                _quota.pop(account_id, None)
        _quota_save()
    acc = ACCOUNTS.get(account_id)
    if acc is not None and (acc.last_error or "").startswith("quota:"):
        acc.last_error = None


def _quota_entries(account_id, model=None, now=None):
    now = time.time() if now is None else now
    with _quota_lock:
        data = _quota.get(account_id, {})
        keys = [k for k in data if (model is None or k in (model, "*"))]
        return {k: dict(data[k]) for k in keys
                if isinstance(data.get(k), dict) and data[k].get("until", 0) > now}


def quota_active(account_id, model=None, now=None):
    return bool(_quota_entries(account_id, model, now))


def _overload_load():
    try:
        with open(OVERLOAD_FILE) as f:
            data = json.load(f)
        if isinstance(data, dict):
            _overload.clear()
            _overload.update(data)
    except Exception:
        pass


def _overload_save():
    try:
        os.makedirs(CACHE, exist_ok=True)
        tmp = OVERLOAD_FILE + ".tmp"
        with open(tmp, "w") as f:
            json.dump(_overload, f, indent=2)
        os.chmod(tmp, 0o600)
        os.replace(tmp, OVERLOAD_FILE)
    except Exception as e:
        log("overload write failed: %s" % e)


def overload_mark(account_id, model, message=""):
    now = time.time()
    until = now + OVERLOAD_SECONDS
    # "Models are under heavy load" is account-wide capacity: bench the
    # whole account (all models) as empty for the cooldown.
    key = "*"
    with _quota_lock:
        _overload.setdefault(account_id, {})[key] = {
            "until": until, "at": now, "message": (message or "")[:300]}
        _overload_save()
    acc = ACCOUNTS.get(account_id)
    if acc is not None:
        acc.last_error = "overloaded: %s" % (message or "")[:200]
        acc.overload_hits += 1
    log("overload account=%s model=%s cooldown=%ds msg=%s"
        % (account_id, key, OVERLOAD_SECONDS, (message or "")[:160]))
    if acc is not None:
        _stop_account_app(acc, "empty (overloaded)")


def overload_clear(account_id, model=None):
    with _quota_lock:
        if model is None:
            _overload.pop(account_id, None)
        else:
            _overload.get(account_id, {}).pop(model or "*", None)
            _overload.get(account_id, {}).pop("*", None)  # whole-account mark
            if not _overload.get(account_id):
                _overload.pop(account_id, None)
        _overload_save()
    acc = ACCOUNTS.get(account_id)
    if acc is not None and (acc.last_error or "").startswith("overloaded:"):
        acc.last_error = None


def _overload_entries(account_id, model=None, now=None):
    now = time.time() if now is None else now
    with _quota_lock:
        data = _overload.get(account_id, {})
        keys = [k for k in data if (model is None or k in (model, "*"))]
        return {k: dict(data[k]) for k in keys
                if isinstance(data.get(k), dict) and data[k].get("until", 0) > now}


def overload_active(account_id, model=None, now=None):
    return bool(_overload_entries(account_id, model, now))


def _account_overload_view(account_id):
    return {k: v for k, v in _overload_entries(account_id).items()
            if v.get("until", 0) > time.time()}


def _select_accounts(model=None, exclude=None, explicit=None):
    exclude = set(exclude or ())
    if explicit:
        ids = [explicit]
    else:
        ids = list(ACCOUNTS)
        pref = _preferred[0]
        if pref in ids:
            ids.remove(pref)
            ids.insert(0, pref)
    out = []
    for aid in ids:
        if aid in exclude:
            continue
        acc = ACCOUNTS.get(aid)
        if acc is None:
            continue
        # A quota mark always wins, even for the preferred/pinned account,
        # so pinning never burns an account past its limit.
        if quota_active(aid, model):
            continue
        out.append(acc)
    if not explicit:
        # Skip overloaded accounts only while another account can serve;
        # if every account is overloaded, still try them instead of 404ing.
        live = [a for a in out if not overload_active(a.id, model)]
        if live:
            out = live
    return out


def _account_quota_view(account_id):
    return {k: v for k, v in _quota_entries(account_id).items()
            if v.get("until", 0) > time.time()}


# ---------------------------------------------------------------- app control

def _exe(pid):
    try:
        return os.path.basename(os.readlink("/proc/%d/exe" % pid))
    except Exception:
        return ""


def _cmdline(pid):
    try:
        with open("/proc/%d/cmdline" % pid, "rb") as f:
            return f.read().replace(b"\0", b" ").decode("utf-8", "replace")
    except Exception:
        return ""


def _proc_marker(pid):
    try:
        with open("/proc/%d/environ" % pid, "rb") as f:
            raw = f.read()
    except Exception:
        return None
    prefix = b"DEEPAI_BRIDGE_ACCOUNT="
    for item in raw.split(b"\0"):
        if item.startswith(prefix):
            return item[len(prefix):].decode("utf-8", "replace")
    return None


def app_running_pids(account=None):
    acc = ACCOUNTS.get(account or "default")
    if acc is None:
        return []
    pids = []
    for d in os.listdir("/proc"):
        if not d.isdigit():
            continue
        pid = int(d)
        if _exe(pid) not in ("deepai-code", "DeepAI Code"):
            continue
        cmd = _cmdline(pid)
        if ("--type=" in cmd or "crashpad" in cmd or "app.asar/node_modules" in cmd
                or ".js " in cmd or ".mjs " in cmd or ".cjs " in cmd):
            continue
        marker = _proc_marker(pid)
        if marker == acc.id or ("--user-data-dir=" + acc.electron) in cmd:
            pids.append(pid)
        elif marker is None and acc.id == "default":
            # A pre-upgrade app keyd or the desktop started has no marker yet.
            if ("--user-data-dir=" not in cmd
                    or ("--user-data-dir=" + acc.electron) in cmd):
                pids.append(pid)
    return pids


def _pick_bin():
    for c in APP_CANDIDATES:
        if c and os.path.exists(c):
            return c
    return None


def _ensure_global_harness(acc):
    """Pin the app to the harness that mints a transport-wide key."""
    settings = os.path.join(acc.home, "userdata/settings.json")
    try:
        with open(settings) as f:
            cfg = json.load(f)
    except FileNotFoundError:
        cfg = {}
    except Exception as e:
        log("[%s] settings unreadable: %s" % (acc.id, e))
        return
    cur = cfg.get("defaultModelSelection") or {}
    if cur.get("instanceId") == GLOBAL_INSTANCE:
        return
    try:
        os.makedirs(os.path.dirname(settings), mode=0o700, exist_ok=True)
        backup = settings + ".keyd.bak"
        if cfg and not os.path.exists(backup):
            with open(backup, "w") as f:
                json.dump(cfg, f, indent=2)
        model = os.environ.get("DEEPAI_GLOBAL_MODEL") or cur.get("model") or GLOBAL_MODEL
        cfg["defaultModelSelection"] = {"instanceId": GLOBAL_INSTANCE,
                                        "model": model}
        tmp = settings + ".tmp"
        with open(tmp, "w") as f:
            json.dump(cfg, f, indent=2)
        os.replace(tmp, settings)
        log("[%s] pinned harness to %s (was %s)"
            % (acc.id, GLOBAL_INSTANCE, cur.get("instanceId")))
    except Exception as e:
        log("[%s] harness pin failed: %s" % (acc.id, e))


def _spawn_app(acc):
    binary = _pick_bin()
    if not binary:
        log("[%s] no app binary found" % acc.id)
        return
    acc.ensure_dirs()
    _ensure_global_harness(acc)
    env = dict(os.environ)
    env["DEEPAI_CODE_HOME"] = acc.home
    # The desktop app reads T3CODE_HOME (state/harness dir) and
    # T3CODE_DESKTOP_USER_DATA_DIR (Electron userData + single-instance lock).
    env["T3CODE_HOME"] = acc.home
    env["T3CODE_DESKTOP_USER_DATA_DIR"] = acc.electron
    env["DEEPAI_BRIDGE_ACCOUNT"] = acc.id
    env["DEEPAI_CAPKEY_LOG"] = acc.cap_log
    env["DISPLAY"] = env.get("DISPLAY") or ":0"
    env["WAYLAND_DISPLAY"] = ""
    env["ELECTRON_OZONE_PLATFORM_HINT"] = "x11"
    if not env.get("XAUTHORITY") or not os.path.exists(env["XAUTHORITY"]):
        cookies = sorted(glob.glob("/run/user/%d/xauth_*" % os.getuid()),
                         key=os.path.getmtime, reverse=True)
        if cookies:
            env["XAUTHORITY"] = cookies[0]
    shim = os.path.join(os.path.dirname(os.path.abspath(__file__)), "capkey.so")
    if os.path.exists(shim):
        env["LD_PRELOAD"] = shim
    args = [binary, "--ozone-platform=x11",
            "--remote-debugging-port=%d" % acc.cdp_port,
            "--user-data-dir=%s" % acc.electron]
    try:
        if os.path.exists(acc.app_log) and os.path.getsize(acc.app_log) > 2 << 20:
            os.replace(acc.app_log, acc.app_log + ".1")
        out = open(acc.app_log, "ab")
    except Exception:
        out = subprocess.DEVNULL
    try:
        proc = subprocess.Popen(args, env=env, stdout=out,
                                stderr=out, stdin=subprocess.DEVNULL,
                                start_new_session=True)
    except Exception as e:
        log("[%s] spawn failed: %s" % (acc.id, e))
        acc.last_error = "spawn failed: %s" % e
        return
    acc.app["proc"], acc.app["bin"] = proc, binary
    acc.app["started"] = time.time()
    log("[%s] spawned %s pid=%s cdp=%d home=%s"
        % (acc.id, binary, proc.pid, acc.cdp_port, acc.home))
    if hasattr(out, "close"):
        out.close()


def reap():
    """Reap orphaned app descendants reparented to us."""
    owned = {acc.app["proc"].pid for acc in ACCOUNTS.values()
             if acc.app.get("proc") is not None}
    for c in _children(os.getpid()):
        if c in owned:
            continue  # Popen.poll() owns this one's exit status
        try:
            os.waitpid(c, os.WNOHANG)
        except Exception:
            pass


def _cpu_ticks(pid):
    try:
        with open("/proc/%d/stat" % pid) as f:
            fields = f.read().rsplit(")", 1)[1].split()
        return int(fields[11]) + int(fields[12])
    except Exception:
        return 0


def app_tree(acc):
    """Every pid of one account's running app: roots plus descendants."""
    tree = []
    for root in app_running_pids(acc.id):
        tree.append(root)
        for p in descendants(root):
            if p not in tree:
                tree.append(p)
    return tree


def _server_tree(acc):
    tree = []
    for root in app_tree(acc):
        if "apps/server" not in _cmdline(root):
            continue
        tree.append(root)
        for p in descendants(root):
            if p not in tree:
                tree.append(p)
    return tree


def touch(acc):
    acc.act["last_touch"] = time.time()


def _busy(acc, samples, window=60.0, min_ticks_per_s=2):
    now = time.time()
    total = sum(_cpu_ticks(p) for p in _server_tree(acc))
    samples.append((now, total))
    while samples and now - samples[0][0] > window:
        samples.pop(0)
    if len(samples) < 2:
        return False
    span = samples[-1][0] - samples[0][0]
    return span > 0 and (samples[-1][1] - samples[0][1]) > span * min_ticks_per_s


def _stop_account_app(acc, reason):
    """SIGTERM an account's app (spawned process group and/or adopted roots).

    Deferred while a request is in flight — idle_monitor retries later.
    No blocking wait: reap()/idle_monitor collect the exit.
    """
    if acc.act["inflight"]:
        log("[%s] stop (%s) deferred: request in flight" % (acc.id, reason))
        return False
    proc = acc.app.get("proc")
    roots = app_running_pids(acc.id)
    if proc is None and not roots:
        return False
    stopped = False
    if proc is not None and proc.poll() is None:
        log("[%s] stopping app pid=%s (%s)" % (acc.id, proc.pid, reason))
        try:
            os.killpg(os.getpgid(proc.pid), signal.SIGTERM)
            stopped = True
        except Exception as e:
            log("[%s] stop failed: %s" % (acc.id, e))
    for pid in roots:
        if proc is not None and pid == proc.pid:
            continue
        try:
            os.kill(pid, signal.SIGTERM)
            stopped = True
        except Exception:
            pass
    if stopped:
        log("[%s] stopping adopted app roots=%s (%s)" % (acc.id, roots, reason))
        acc.app["proc"] = None
        acc.cache.update(token=None, url=None, pid=None)
    return stopped


def _cleanup_files():
    """Hourly sweep: stale KWin activate scripts + oversized logs."""
    removed = 0
    try:
        for p in glob.glob(os.path.join(CACHE, "accounts", "activate-*.js")):
            if time.time() - os.path.getmtime(p) > 86400:
                os.remove(p)
                removed += 1
    except Exception:
        pass
    seen = set()
    for acc in ACCOUNTS.values():
        for p, limit in ((acc.app_log, 4 << 20), (acc.cap_log, 8 << 20)):
            if p in seen:
                continue
            seen.add(p)
            try:
                if os.path.getsize(p) > limit:
                    os.replace(p, p + ".1")
                    removed += 1
            except Exception:
                pass
    if removed:
        log("cleanup removed/rotated %d files" % removed)
    return removed


def idle_monitor():
    samples = {}
    last_cleanup = 0.0
    while True:
        time.sleep(15)
        reap()
        if time.time() - last_cleanup > 3600:
            last_cleanup = time.time()
            _cleanup_files()
        for acc in list(ACCOUNTS.values()):
            proc = acc.app.get("proc")
            if proc is not None and proc.poll() is not None:
                log("[%s] app exited rc=%s after %.0fs"
                    % (acc.id, proc.returncode,
                       time.time() - acc.app.get("started", 0.0)))
                acc.app["proc"] = None
                acc.cache.update(token=None, url=None, pid=None)
                continue
            roots = app_running_pids(acc.id) if proc is None else []
            if proc is None and not roots:
                continue
            if acc.act["inflight"] or time.time() - acc.act["last_touch"] < IDLE_SECONDS:
                continue
            s = samples.setdefault(acc.id, [])
            if _busy(acc, s):
                continue
            if proc is None:
                # Adopted/orphaned app (e.g. keyd restarted): idle-close
                # it too instead of leaving it running forever.
                log("[%s] idle %ds, stopping adopted app roots=%s"
                    % (acc.id, int(time.time() - acc.act["last_touch"]), roots))
                _stop_account_app(acc, "idle adopted")
                continue
            log("[%s] idle %ds, stopping app pid=%s"
                % (acc.id, int(time.time() - acc.act["last_touch"]), proc.pid))
            try:
                os.killpg(os.getpgid(proc.pid), 15)
                time.sleep(5)
                os.killpg(os.getpgid(proc.pid), 9)
            except Exception as e:
                log("[%s] stop failed: %s" % (acc.id, e))
            acc.app["proc"] = None
            acc.cache.update(token=None, url=None, pid=None)


# ------------------------------------------------------------ token discovery

def _children(pid):
    out = []
    for d in os.listdir("/proc"):
        if not d.isdigit():
            continue
        try:
            with open("/proc/%s/stat" % d) as f:
                fields = f.read().rsplit(")", 1)[1].split()
            if int(fields[1]) == pid:
                out.append(int(d))
        except Exception:
            continue
    return out


def descendants(root=None):
    root = root or os.getpid()
    children = {}
    for d in os.listdir("/proc"):
        if not d.isdigit():
            continue
        try:
            with open("/proc/%s/stat" % d) as f:
                ppid = int(f.read().rsplit(")", 1)[1].split()[1])
        except Exception:
            continue
        children.setdefault(ppid, []).append(int(d))
    seen, stack = [], [root]
    while stack:
        p = stack.pop()
        for c in children.get(p, ()):
            if c not in seen:
                seen.append(c)
                stack.append(c)
    return seen


ENV_TOKEN_KEYS = ("T3_DEEPAI_OPENCODE_TOKEN", "T3_DEEPAI_MODEL_TOKEN",
                  "T3_DEEPAI_MODEL_TOKEN_SHELL", "T3_DEEPAI_QUERY_TOKEN")


def env_tokens(acc):
    out = []
    for pid in app_tree(acc):
        try:
            with open("/proc/%d/environ" % pid, "rb") as f:
                raw = f.read()
        except Exception:
            continue
        for item in raw.split(b"\0"):
            if b"=" not in item:
                continue
            key, value = item.split(b"=", 1)
            if key.decode("utf-8", "replace") in ENV_TOKEN_KEYS and value:
                token = value.decode("utf-8", "replace")
                if token not in out:
                    out.append(token)
    return out


def memory_tokens(pid, limit=4000, deadline=None, max_normal=500):
    priority, normal, seen = [], [], set()

    def add(s, bucket):
        if bucket is normal and len(normal) >= max_normal:
            return
        if s and s not in seen:
            seen.add(s)
            bucket.append(s)

    buf = ctypes.create_string_buffer(CHUNK)
    try:
        with open("/proc/%d/maps" % pid) as f:
            maps = [line.split() for line in f if line.strip()]
    except Exception:
        return priority + normal
    for m in maps:
        if len(m) < 2 or "r" not in m[1] or m[1].startswith("r-x"):
            continue
        try:
            start, end = (int(x, 16) for x in m[0].split("-"))
        except Exception:
            continue
        off = start
        while off < end:
            if deadline is not None and time.time() > deadline:
                return (priority + normal)[:limit]
            n = min(CHUNK, end - off)
            iov = _IOVec(ctypes.cast(buf, ctypes.c_void_p), n)
            try:
                got = _libc.process_vm_readv(pid, ctypes.byref(iov), 1,
                                             ctypes.byref(_IOVec(ctypes.c_void_p(off), n)), 1, 0)
            except Exception:
                got = -1
            if got > 0:
                data = buf.raw[:got]
                for b in BEARER.findall(data):
                    add(b.decode("utf-8", "replace"), priority)
                for b in BEARER16.findall(data):
                    add(b.decode("utf-16-le", "replace"), priority)
                for h in HEX64.findall(data):
                    add(h.decode(), normal)
                if len(priority) + len(normal) >= limit * 4:
                    return (priority + normal)[:limit]
            off += n
    return (priority + normal)[:limit]


def listening_ports(pids):
    ports = set()
    try:
        out = subprocess.run(["ss", "-ltnpH"], capture_output=True, text=True, timeout=10).stdout
    except Exception:
        return ports
    for line in out.splitlines():
        if "127.0.0.1:" not in line:
            continue
        try:
            port = int(line.split("127.0.0.1:")[1].split()[0])
        except Exception:
            continue
        if any("pid=%d," % p in line for p in pids):
            ports.add(port)
    return ports


def managed_urls(acc):
    urls = []
    paths = ([os.path.join(acc.home, "userdata/deepai/opencode/opencode.json")]
             + (MANAGED_LEGACY if acc.id == "default" else []))
    for path in paths:
        try:
            with open(path) as f:
                cfg = json.load(f)
            for p in (cfg.get("providers") or {}).values():
                base = ((p.get("settings") or {}).get("baseURL")) or ""
                if base:
                    urls.append(base.rstrip("/"))
        except Exception:
            continue
    return urls


def _classify(status, text):
    """Upstream error -> "overloaded", "quota" or "no".

    Overload is checked first: a busy server (e.g. "models are under
    heavy load") is an empty-mark/cooldown, not a Theos quota block,
    and the key itself is still valid.
    """
    text = (text or "").lower()
    if any(w in text for w in OVERLOAD_WORDS) or status in (503, 529):
        return "overloaded"
    if status in (403, 429) and any(w in text for w in (
            "theos", "rate limit", "too many requests", "daily limit",
            "quota", "try again at")):
        return "quota"
    return "no"


def _validate(url, token, model):
    """Probe one key/model pair: "ok", "quota" or "no"."""
    body = json.dumps({
        "model": model,
        "messages": [
            {"role": "system", "content": "You are a helpful assistant."},
            {"role": "user", "content": "Reply with one word: OK"},
        ],
        "max_tokens": 1,
        "tools": [{"type": "function", "function": {
            "name": "noop", "description": "noop",
            "parameters": {"type": "object", "properties": {}}}}],
    }).encode()
    req = urllib.request.Request(url + "/chat/completions", data=body, method="POST")
    req.add_header("Authorization", "Bearer " + token)
    req.add_header("Content-Type", "application/json")
    try:
        with urllib.request.urlopen(req, timeout=20) as resp:
            return "ok" if resp.status == 200 else "no"
    except urllib.error.HTTPError as e:
        try:
            text = e.read().decode("utf-8", "replace").lower()
        except Exception:
            text = ""
        return _classify(e.code, text)
    except Exception:
        return "no"


def _valid(url, token):
    return _validate(url, token, VALIDATE_MODELS[0]) == "ok"


def _is_transport(url, cache={}):
    now = time.time()
    if url in cache and now - cache[url][0] < 60:
        return cache[url][1]
    req = urllib.request.Request(url + "/chat/completions", data=b"{}", method="POST")
    req.add_header("Content-Type", "application/json")
    ok = False
    try:
        with urllib.request.urlopen(req, timeout=5):
            pass
    except urllib.error.HTTPError as e:
        ok = b"authentication required" in e.read()
    except Exception:
        pass
    cache[url] = (now, ok)
    return ok


def keyfile_tokens(acc, limit=50):
    out = []
    try:
        with open(acc.cap_log) as f:
            lines = f.readlines()[-limit:]
    except Exception:
        return out
    for line in reversed(lines):
        parts = line.split()
        if len(parts) == 2 and parts[1] not in out:
            out.append(parts[1])
    return out


REJECT_TTL = 90
_rejected = {}


def _match(candidates, urls, pid, deadline=None, models=None, account_id=None):
    now = time.time()
    for token in dict.fromkeys(candidates):
        for url in urls:
            for model in (models or VALIDATE_MODELS):
                key = (url, token, model)
                if _rejected.get(key, 0.0) > now:
                    continue
                if deadline is not None and time.time() > deadline:
                    return None
                state = _validate(url, token, model)
                if state in ("ok", "quota", "overloaded"):
                    log("VALID key account=%s pid=%s url=%s model=%s (%s)"
                        % (account_id, pid, url, model, state))
                    return url, token, pid
                _rejected[key] = time.time() + REJECT_TTL
    for key, expiry in list(_rejected.items()):
        if expiry < now:
            del _rejected[key]
    return None


def _scan_order(acc):
    tree = [p for p in app_tree(acc)
            if "--type=" not in _cmdline(p) and "crashpad" not in _cmdline(p)]
    groups = (
        [p for p in tree if "dsh/lib/bin.js" in _cmdline(p)],
        app_running_pids(acc.id),
        [p for p in tree if "apps/server" in _cmdline(p)],
    )
    order = []
    for group in groups:
        for p in group:
            if p not in order:
                order.append(p)
    return order


def discover(acc, deadline=None, models=None):
    pids = _scan_order(acc)
    if not pids:
        return None
    urls = []
    for u in managed_urls(acc) + ["http://127.0.0.1:%d/v1" % p
                                  for p in sorted(listening_ports(pids))]:
        if u not in urls:
            urls.append(u)
    urls = [u for u in urls if _is_transport(u)]
    if not urls:
        log("[%s] no model transport among %s" % (acc.id, pids))
        return None
    env = env_tokens(acc)
    if env:
        hit = _match(env, urls, pids[0], deadline, models, acc.id)
        if hit:
            log("[%s] env key pid=%s" % (acc.id, hit[2]))
            return hit
    candidates = keyfile_tokens(acc)
    log("[%s] captured-header candidates=%d" % (acc.id, len(candidates)))
    if candidates:
        hit = _match(candidates, urls, pids[0], deadline, models, acc.id)
        if hit:
            return hit
    for pid in pids:
        found = memory_tokens(pid, deadline=deadline)
        log("[%s] pid=%s candidates=%d" % (acc.id, pid, len(found)))
        fresh = [t for t in found if t not in candidates]
        candidates.extend(fresh)
        if fresh:
            hit = _match(fresh, urls, pid, deadline, models, acc.id)
            if hit:
                return hit
        if deadline is not None and time.time() > deadline:
            break
    log("[%s] scan pids=%s urls=%s candidates=%d"
        % (acc.id, pids, urls, len(candidates)))
    hit = _match(candidates, urls, pids[0], deadline, models, acc.id)
    if hit:
        return hit
    log("[%s] no valid key among %d candidates" % (acc.id, len(candidates)))
    return None


def _adopt_running(acc):
    if not app_running_pids(acc.id):
        return False
    proc = acc.app.get("proc")
    if proc is not None and proc.poll() is None:
        return True
    acc.app["proc"] = None
    acc.app["started"] = 0.0
    return True


def _port_alive(url):
    try:
        host, port = url.split("//", 1)[1].split("/", 1)[0].rsplit(":", 1)
        with socket.create_connection((host, int(port)), timeout=1.5):
            return True
    except Exception:
        return False


def _capkey_loaded(pids):
    for pid in pids:
        try:
            with open("/proc/%d/maps" % pid) as f:
                if "capkey.so" in f.read():
                    return True
        except Exception:
            continue
    return False


def _harness_pids(acc):
    return [p for p in app_tree(acc) if "dsh/lib/bin.js" in _cmdline(p)]


def _cdp_env(acc):
    env = dict(os.environ)
    env["DEEPAI_CDP_PORT"] = str(acc.cdp_port)
    pids = app_running_pids(acc.id)
    if pids:
        env["DEEPAI_WINDOW_PID"] = str(pids[0])
    return env


def _warmup(acc, deadline, force=False):
    if not WARMUP:
        return False
    if acc.warm["busy"]:
        return False
    if _harness_pids(acc) and not force:
        return True
    # One warmup prompt per app pid per minute: repeated ensures (client
    # retries) otherwise spam the DeepAI thread with OK turns.
    roots = app_running_pids(acc.id)
    main_pid = roots[0] if roots else None
    if (not force and main_pid and acc.warm.get("pid") == main_pid
            and time.time() - acc.warm.get("ts", 0) < 60):
        return False
    if not os.path.exists(_cdp):
        log("[%s] warmup unavailable: %s missing" % (acc.id, _cdp))
        return False
    # X11 warmup types into the focused window: only one account may
    # warm up at a time, or focus fights leak text into other apps.
    if not _warmup_lock.acquire(blocking=False):
        return False
    acc.warm["busy"], acc.warm["ts"] = True, time.time()
    acc.warm["pid"] = main_pid
    try:
        began = time.time()
        before = set(_harness_pids(acc))
        # New accounts open the home/new-thread screen with the composer
        # centered; existing threads keep it at the bottom. Try centered first
        # with a short wait, then the bottom.
        for mode, wait in (("center", 8), ("bottom", 20)):
            if mode == "bottom":
                try:
                    subprocess.run([sys.executable, _cdp, "esc"],
                                   capture_output=True, timeout=15, env=_cdp_env(acc))
                except Exception:
                    pass
                time.sleep(1)
            env = _cdp_env(acc)
            env["DEEPAI_SEND_POS"] = mode
            try:
                r = subprocess.run([sys.executable, _cdp, "send", WARMUP_TEXT],
                                   capture_output=True, timeout=30, env=env)
                if r.returncode != 0:
                    log("[%s] warmup send failed rc=%s: %s"
                        % (acc.id, r.returncode,
                           (r.stderr or r.stdout).decode("utf-8", "replace").strip()[-300:]))
            except Exception as e:
                log("[%s] warmup failed: %s" % (acc.id, e))
                continue
            until = min(deadline, time.time() + wait)
            while time.time() < until:
                if set(_harness_pids(acc)) - before:
                    log("[%s] warmup started a harness after %.0fs"
                        % (acc.id, time.time() - began))
                    time.sleep(2)
                    return True
                time.sleep(0.5)
        log("[%s] warmup produced no harness" % acc.id)
    finally:
        acc.warm["busy"] = False
        _warmup_lock.release()
    return False


def _store(acc, hit):
    acc.cache.update(url=hit[0], token=hit[1], pid=hit[2], ts=time.time(),
                     validated=time.time())
    acc.last_error = None
    try:
        os.makedirs(acc.cache_dir, exist_ok=True)
        tmp = acc.state_path + ".tmp"
        with open(tmp, "w") as f:
            json.dump({"account": acc.id, "url": hit[0], "token": hit[1],
                       "pid": hit[2], "ts": time.time()}, f)
        os.chmod(tmp, 0o600)
        os.replace(tmp, acc.state_path)
    except Exception as e:
        log("[%s] state write failed: %s" % (acc.id, e))


_ensure_locks = {}
_ensure_locks_guard = threading.Lock()


def _ensure_lock(account_id):
    with _ensure_locks_guard:
        return _ensure_locks.setdefault(account_id, threading.Lock())


def ensure(acc, deadline, refresh=False, models=None):
    # Single-flight per account: duplicate client retries (opencode
    # auto-resume) must not run parallel capture loops/scans/probes.
    lock = _ensure_lock(acc.id)
    if not lock.acquire(timeout=max(0.0, deadline - time.time())):
        return None
    try:
        return _ensure_inner(acc, deadline, refresh=refresh, models=models)
    finally:
        lock.release()


def _ensure_inner(acc, deadline, refresh=False, models=None):
    began = time.time()
    hit = None if refresh else _cached(acc, models=models)
    if hit:
        return hit
    with _spawn_lock:
        if not app_running_pids(acc.id):
            _spawn_app(acc)
    while time.time() < deadline and not app_running_pids(acc.id):
        time.sleep(1)
    if not app_running_pids(acc.id):
        log("[%s] on-demand: app did not start" % acc.id)
        acc.last_error = "app did not start"
        return None
    warmed = False
    while time.time() < deadline:
        if not app_running_pids(acc.id):
            with _spawn_lock:
                if not app_running_pids(acc.id):
                    _spawn_app(acc)
            time.sleep(2)
            continue
        _adopt_running(acc)
        if acc.app.get("proc") is None and not _capkey_loaded(app_running_pids(acc.id)):
            hit = discover(acc, deadline=min(deadline, time.time() + 15), models=models)
            if hit:
                _store(acc, hit)
                return hit
            if ADOPT_FOREIGN and not _harness_pids(acc):
                log("[%s] foreign app is idle: restarting it through keyd to enable capture"
                    % acc.id)
                for pid in app_running_pids(acc.id):
                    try:
                        os.kill(pid, signal.SIGTERM)
                    except Exception:
                        pass
                time.sleep(3)
                with _spawn_lock:
                    if not app_running_pids(acc.id):
                        _spawn_app(acc)
                continue
            log("[%s] foreign app has a turn in flight and cannot be captured "
                "(ptrace_scope=1, capkey not preloaded); finish the turn, then retry"
                % acc.id)
            acc.last_error = "foreign app not capturable"
            return None
        if not warmed:
            warmed = True
            # A profile that already completed a turn has a valid token in its
            # cap log; try it before spending the deadline on UI warmup.
            hit = discover(acc, deadline=min(deadline, time.time() + 3),
                           models=models)
            if hit:
                _store(acc, hit)
                log("[%s] on-demand key pid=%s after %.0fs"
                    % (acc.id, hit[2], time.time() - began))
                return hit
            if WARMUP:
                _warmup(acc, min(deadline, time.time() + 30), force=refresh)
        hit = discover(acc, deadline=min(deadline, time.time() + 15), models=models)
        if hit:
            _store(acc, hit)
            log("[%s] on-demand key pid=%s after %.0fs"
                % (acc.id, hit[2], time.time() - began))
            return hit
        time.sleep(0.5)
    log("[%s] on-demand capture timed out after %.0fs" % (acc.id, time.time() - began))
    if not acc.last_error:
        acc.last_error = "capture timed out"
    return None


def _cached(acc, max_age=TOKEN_TTL, models=None):
    c = acc.cache
    if not c["token"] or not c["pid"] or not os.path.exists("/proc/%d" % c["pid"]):
        return None
    if time.time() - c.get("validated", 0.0) <= max_age and _port_alive(c["url"]):
        return c["url"], c["token"], c["pid"]
    if c["url"] and any(_validate(c["url"], c["token"], m) in ("ok", "quota", "overloaded")
                        for m in (models or VALIDATE_MODELS)):
        c["validated"] = time.time()
        return c["url"], c["token"], c["pid"]
    log("[%s] cached key stopped validating pid=%s" % (acc.id, c["pid"]))
    c.update(token=None, url=None, pid=None)
    return None


def _scan_worker(acc):
    try:
        hit = discover(acc, deadline=time.time() + 120)
        if hit:
            _store(acc, hit)
        else:
            acc.cache["ts"] = time.time()
    except Exception as e:
        log("[%s] scan failed: %s" % (acc.id, e))
    finally:
        acc.scan["running"] = False


def current(acc):
    hit = _cached(acc)
    if hit:
        return hit
    if not acc.scan["running"] and time.time() - acc.cache["ts"] >= 5:
        acc.scan["running"] = True
        threading.Thread(target=_scan_worker, args=(acc,), daemon=True).start()
    return None


def catalog_models(acc):
    roots = [acc.home]
    if acc.id == "default":
        roots.append(os.path.expanduser("~/Applications/DeepAI Code.home/.deepai-code"))
    for root in roots:
        try:
            with open(os.path.join(root, "userdata/deepai/pi/deepai/models.json")) as f:
                models = json.load(f)["providers"]["deepai"]["models"]
            return [m["id"] for m in models if m["id"] not in UNAVAILABLE_MODELS]
        except Exception:
            continue
    return []


def _account_capable(acc):
    now = time.time()
    hit = _cached(acc) or current(acc)
    if not hit:
        return []
    url, token = hit[0], hit[1]
    if (acc.cap["models"] is not None and acc.cap.get("token") == token
            and now - acc.cap["ts"] < CAP_TTL):
        return acc.cap["models"]
    ids = catalog_models(acc)
    with _cap_lock:
        got, quota = [], []
        for model in ids:
            state = _validate(url, token, model)
            if state == "ok":
                got.append(model)
            elif state == "quota":
                got.append(model)
                quota.append(model)
            elif state == "overloaded":
                got.append(model)
        if quota:
            log("[%s] capability: %d/%d answered, %d quota-blocked"
                % (acc.id, len(got) - len(quota), len(ids), len(quota)))
        acc.cap.update(token=token, models=got, ts=time.time())
    log("[%s] capability: %d/%d models for the current key"
        % (acc.id, len(got), len(ids)))
    return got


def capable_models():
    got_set = None
    for acc in list(ACCOUNTS.values()):
        models = _account_capable(acc)
        if models:
            got_set = set(models) if got_set is None else got_set | set(models)
    if got_set is None:
        return [], "no key"
    got = sorted(got_set)
    changed = got != _cap_union.get("written")
    _cap_union["written"] = got
    try:
        path = os.path.join(CACHE, "capable.json")
        tmp = path + ".tmp"
        with open(tmp, "w") as f:
            json.dump({"models": got, "ts": time.time()}, f)
        os.replace(tmp, path)
    except Exception as e:
        log("capable write failed: %s" % e)
    if changed:
        try:
            subprocess.Popen([os.path.expanduser("~/.local/bin/deepai-model-sync")],
                             stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        except Exception:
            pass
    return got, "probed"


def _seed_cache():
    for acc in ACCOUNTS.values():
        try:
            with open(acc.state_path) as f:
                d = json.load(f)
            if d.get("token") and d.get("pid") and os.path.exists("/proc/%d" % d["pid"]):
                acc.cache.update(url=d["url"], token=d["token"], pid=d["pid"],
                                 ts=d.get("ts", 0.0))
        except Exception:
            continue


# --------------------------------------------------------------------- server

class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):
        pass

    def _json(self, code, obj):
        body = json.dumps(obj).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        path, _, query = self.path.partition("?")
        path = path.rstrip("/")
        query = parse_qs(query)
        if path == "/launch":
            aid = (query.get("account", ["default"])[0] or "default")
            if aid not in ACCOUNTS:
                try:
                    add_account(aid)
                except ValueError as e:
                    self._json(400, {"error": str(e)})
                    return
            acc = ACCOUNTS[aid]
            with _spawn_lock:
                started = False
                if not app_running_pids(acc.id):
                    _spawn_app(acc)
                    started = True
            for _ in range(40):
                if app_running_pids(acc.id):
                    break
                time.sleep(0.5)
            pids = app_running_pids(acc.id)
            touch(acc)
            self._json(200, {"ok": bool(pids), "account": acc.id,
                             "pid": pids[0] if pids else None,
                             "started": started})
        elif path == "/models":
            models, source = capable_models()
            self._json(200, {"models": models, "source": source})
        elif path == "/accounts":
            out = []
            for acc in ACCOUNTS.values():
                _refresh_identity(acc)
                pids = app_running_pids(acc.id)
                q = _account_quota_view(acc.id)
                ov = _account_overload_view(acc.id)
                state = "empty" if q else ("overload" if ov else
                                           ("ready" if acc.cache["token"] else
                                            ("running" if pids else "stopped")))
                out.append({
                    "id": acc.id,
                    "username": acc.username,
                    "state": state,
                    "running": bool(pids),
                    "pid": pids[0] if pids else None,
                    "cdp_port": acc.cdp_port,
                    "home": acc.home,
                    "last_used": acc.last_used or None,
                    "last_error": acc.last_error,
                    "quota_hits": acc.quota_hits,
                    "quota": q,
                    "overload_hits": acc.overload_hits,
                    "overload": ov,
                    "preferred": acc.id == _preferred[0],
                })
            self._json(200, {"accounts": out, "preferred": _preferred[0]})
        elif path == "/health":
            pids = app_running_pids("default")
            oldest = min((int(time.time() - a.act["last_touch"])
                          for a in ACCOUNTS.values()), default=0)
            self._json(200, {"ok": bool(pids), "app_pid": pids[0] if pids else None,
                             "idle": oldest,
                             "accounts": len(ACCOUNTS)})
        elif path == "/token":
            try:
                wait = int(query.get("wait", ["0"])[0])
            except Exception:
                wait = 0
            refresh = query.get("refresh", ["0"])[0] not in ("0", "")
            models = [m for m in query.get("model", []) if m]
            explicit = (query.get("account", [""])[0] or None)
            exclude = []
            for val in query.get("exclude", []):
                exclude.extend(x for x in val.split(",") if x)
            if refresh and not wait:
                wait = 60
            wait = max(0, min(MAX_WAIT, wait))
            candidates = _select_accounts(models[0] if models else None,
                                          exclude, explicit)
            if explicit and explicit not in ACCOUNTS:
                self._json(404, {"error": "unknown account %s" % explicit})
                return
            if not candidates:
                msg = "no tool-capable key found"
                if models:
                    msg += " for model %s" % models[0]
                if exclude:
                    msg += " (excluded %s)" % ",".join(exclude)
                self._json(404, {"error": msg})
                return
            hit = None
            chosen = None
            if wait or refresh:
                for acc in candidates:
                    deadline = time.time() + wait
                    remaining = deadline - time.time()
                    if remaining <= 0:
                        break
                    acc.act["inflight"] += 1
                    try:
                        hit = ensure(acc, deadline, refresh=refresh,
                                     models=models or None)
                    finally:
                        acc.act["inflight"] -= 1
                    if hit:
                        chosen = acc
                        break
                    if not refresh:
                        exclude.append(acc.id)
            else:
                for acc in candidates:
                    hit = current(acc)
                    if hit:
                        chosen = acc
                        break
            if hit and chosen:
                touch(chosen)
                chosen.last_used = time.time()
                self._json(200, {"url": hit[0], "token": hit[1],
                                 "pid": hit[2], "account": chosen.id})
            else:
                msg = "no tool-capable key found"
                if models:
                    msg += " for model %s" % models[0]
                self._json(404, {"error": msg})
        else:
            self._json(404, {"error": "unknown path"})

    def do_POST(self):
        path, _, _ = self.path.partition("?")
        path = path.rstrip("/")
        if path not in ("/quota", "/overload", "/pin", "/accounts/add"):
            self._json(404, {"error": "unknown path"})
            return
        try:
            length = int(self.headers.get("Content-Length") or 0)
            data = json.loads(self.rfile.read(length) or b"{}")
        except Exception:
            self._json(400, {"error": "invalid json"})
            return
        if path == "/accounts/add":
            aid = (data.get("account") or "").strip()
            try:
                acc = add_account(aid)
            except ValueError as e:
                self._json(400, {"error": str(e)})
                return
            started = False
            if data.get("launch"):
                with _spawn_lock:
                    if not app_running_pids(acc.id):
                        acc.ensure_dirs()
                        _spawn_app(acc)
                        started = True
            self._json(200, {"ok": True, "account": acc.id,
                             "started": started, "home": acc.home})
            return
        if path == "/pin":
            aid = (data.get("account") or "").strip() or None
            if aid is not None and aid not in ACCOUNTS:
                self._json(404, {"error": "unknown account %s" % aid})
                return
            pref = set_preferred(aid)
            self._json(200, {"ok": True, "preferred": pref})
            return
        aid = data.get("account")
        model = data.get("model")
        action = data.get("action") or "mark"
        if aid not in ACCOUNTS:
            self._json(404, {"error": "unknown account %s" % aid})
            return
        if path == "/overload":
            if action == "clear":
                overload_clear(aid, model)
            elif action == "mark":
                overload_mark(aid, model, data.get("message") or "")
            else:
                self._json(400, {"error": "action must be mark or clear"})
                return
            self._json(200, {"ok": True, "account": aid,
                             "overload": _account_overload_view(aid)})
            return
        if action == "clear":
            quota_clear(aid, model)
        elif action == "mark":
            quota_mark(aid, model, data.get("message") or "")
        else:
            self._json(400, {"error": "action must be mark or clear"})
            return
        self._json(200, {"ok": True, "account": aid,
                         "quota": _account_quota_view(aid)})


def become_subreaper():
    try:
        libc = ctypes.CDLL("libc.so.6", use_errno=True)
        if libc.prctl(36, 1, 0, 0, 0) != 0:
            log("subreaper failed errno=%d" % ctypes.get_errno())
    except Exception as e:
        log("subreaper error %s" % e)


def main():
    if len(sys.argv) >= 3 and sys.argv[1] == "add-account":
        _init_accounts()
        _quota_load()
        _overload_load()
        try:
            acc = add_account(sys.argv[2])
        except ValueError as e:
            raise SystemExit(str(e))
        print("account %s ready: home=%s electron=%s cdp=%d\n"
              "login: curl -s 'http://127.0.0.1:8797/launch?account=%s' then log in "
              "in that app window" % (acc.id, acc.home, acc.electron, acc.cdp_port, acc.id))
        return
    os.makedirs(CACHE, exist_ok=True)
    _init_accounts()
    _quota_load()
    _overload_load()
    become_subreaper()
    _seed_cache()
    threading.Thread(target=idle_monitor, daemon=True).start()
    srv = ThreadingHTTPServer(("127.0.0.1", 8797), Handler)
    log("keyd listening on 127.0.0.1:8797 accounts=%s"
        % ",".join(ACCOUNTS))
    srv.serve_forever()


if __name__ == "__main__":
    main()
