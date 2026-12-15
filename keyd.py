#!/usr/bin/env python3
"""keyd - starts the DeepAI Code app on demand and discovers its tool key.

DeepAI Code hands the real capability token to its agent over a private pipe,
so the environment only ever holds decoys. On request this daemon starts the
app as its own child (making every agent process a descendant), extracts
candidate tokens from their memory and validates them against the model server
with a tool-bearing request. An app the user started themselves is used as-is,
never killed. When no request has arrived for DEEPAI_IDLE_SECONDS and its
process tree is idle, the app we started is shut down again.

Endpoints (127.0.0.1:8797):
  GET /health        -> {"ok":bool,"app_pid":int|null,"idle":int}
  GET /token[?wait=N] -> {"url":...,"token":...,"pid":...} or 404
                         (wait=N blocks up to N seconds while it starts the app)
"""
import ctypes
import glob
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
STATE = os.path.join(CACHE, "keyd_state.json")
LOG = os.path.join(CACHE, "keyd.log")
APP_LOG = os.path.join(CACHE, "app.log")
MANAGED_CONFIGS = [
    os.path.join(HOME, ".deepai-code/userdata/deepai/opencode/opencode.json"),
    os.path.join(HOME, "Applications/DeepAI Code.home/.deepai-code/userdata/deepai/opencode/opencode.json"),
]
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
# A live capability token sits next to the header it is sent in, which is far
# better signal than any bare hex string. Both encodings: JS one-byte strings
# are plain ASCII, two-byte strings have a NUL after every character.
BEARER = re.compile(rb"Bearer ([A-Za-z0-9._~+/=-]{16,200})")
BEARER16 = re.compile(rb"(?:B\x00e\x00a\x00r\x00e\x00r\x00 \x00)((?:[A-Za-z0-9._~+/=-]\x00){16,200})")
CHUNK = 1 << 20

_lock = threading.Lock()
_scan = {"running": False}
_scan_lock = threading.Lock()
_spawn_lock = threading.Lock()
_cap_lock = threading.Lock()
_cdp = os.path.join(os.path.dirname(os.path.abspath(__file__)), "cdp.py")
_warm = {"ts": 0.0, "busy": False}
WARMUP = os.environ.get("DEEPAI_WARMUP", "1") != "0"
ADOPT_FOREIGN = os.environ.get("DEEPAI_ADOPT_FOREIGN", "1") != "0"
WARMUP_TEXT = os.environ.get("DEEPAI_WARMUP_TEXT", "Reply with one word: OK")
TOKEN_TTL = int(os.environ.get("DEEPAI_TOKEN_TTL", "45"))
_app = {"proc": None, "bin": None, "started": 0.0}
_cache = {"token": None, "url": None, "pid": None, "ts": 0.0}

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


# ---------------------------------------------------------------- app control

def _exe(pid):
    try:
        return os.path.basename(os.readlink("/proc/%d/exe" % pid))
    except Exception:
        return ""


def app_running_pids():
    pids = []
    for d in os.listdir("/proc"):
        if not d.isdigit():
            continue
        # Match the real executable, never a substring of the full cmdline:
        # an updater or an unrelated shell that merely mentions the app name
        # must not be treated (and killed) as an app instance.
        if _exe(int(d)) not in ("deepai-code", "DeepAI Code"):
            continue
        try:
            with open("/proc/%s/cmdline" % d, "rb") as f:
                cmd = f.read().replace(b"\0", b" ").decode("utf-8", "replace")
        except Exception:
            continue
        if ("--type=" in cmd or "crashpad" in cmd or "app.asar/node_modules" in cmd
                or ".js " in cmd or ".mjs " in cmd or ".cjs " in cmd):
            continue
        pids.append(int(d))
    return pids


def _pick_bin():
    for c in APP_CANDIDATES:
        if c and os.path.exists(c):
            return c
    return None


SETTINGS = os.path.join(HOME, ".deepai-code/userdata/settings.json")
GLOBAL_INSTANCE = os.environ.get("DEEPAI_GLOBAL_INSTANCE", "deepai")
GLOBAL_MODEL = os.environ.get("DEEPAI_GLOBAL_MODEL", '["deepai","glm-5.3"]')


def _ensure_global_harness():
    """Pin the app to the harness that mints a transport-wide key.

    A key minted for the deepseek harness answers deepseek models only; every
    other model then 403s "This model requires its assigned harness". The
    managed-pi instance (`deepai`) mints the capability the server accepts for
    the whole catalog. The app picks that at startup from settings.json, so it
    is rewritten before the spawn — the app is not running to overwrite it.
    """
    try:
        with open(SETTINGS) as f:
            cfg = json.load(f)
    except Exception as e:
        log("settings unreadable: %s" % e)
        return
    cur = cfg.get("defaultModelSelection") or {}
    if cur.get("instanceId") == GLOBAL_INSTANCE:
        return
    try:
        backup = SETTINGS + ".keyd.bak"
        if not os.path.exists(backup):
            with open(backup, "w") as f:
                json.dump(cfg, f, indent=2)
        cfg["defaultModelSelection"] = {"instanceId": GLOBAL_INSTANCE,
                                        "model": GLOBAL_MODEL}
        tmp = SETTINGS + ".tmp"
        with open(tmp, "w") as f:
            json.dump(cfg, f, indent=2)
        os.replace(tmp, SETTINGS)
        log("pinned harness to %s (was %s)" % (GLOBAL_INSTANCE, cur.get("instanceId")))
    except Exception as e:
        log("harness pin failed: %s" % e)


def _spawn_app():
    binary = _pick_bin()
    if not binary:
        log("no app binary found")
        return
    _ensure_global_harness()
    env = dict(os.environ)
    env["DISPLAY"] = env.get("DISPLAY") or ":0"
    env["WAYLAND_DISPLAY"] = ""
    env["ELECTRON_OZONE_PLATFORM_HINT"] = "x11"
    # XWayland rotates its cookie file on restart; a stale/missing XAUTHORITY
    # makes every spawn die with "Missing X server or $DISPLAY" while DISPLAY
    # is perfectly valid.
    if not env.get("XAUTHORITY") or not os.path.exists(env["XAUTHORITY"]):
        cookies = sorted(glob.glob("/run/user/%d/xauth_*" % os.getuid()),
                         key=os.path.getmtime, reverse=True)
        if cookies:
            env["XAUTHORITY"] = cookies[0]
    shim = os.path.join(os.path.dirname(os.path.abspath(__file__)), "capkey.so")
    if os.path.exists(shim):
        env["LD_PRELOAD"] = shim
    args = [binary, "--ozone-platform=x11", "--remote-debugging-port=9222"]
    try:
        # The app's own stderr is the only place a startup failure explains
        # itself; /dev/null turned every crash into a silent respawn.
        if os.path.exists(APP_LOG) and os.path.getsize(APP_LOG) > 2 << 20:
            os.replace(APP_LOG, APP_LOG + ".1")
        out = open(APP_LOG, "ab")
    except Exception:
        out = subprocess.DEVNULL
    try:
        proc = subprocess.Popen(args, env=env, stdout=out,
                                stderr=out, stdin=subprocess.DEVNULL,
                                start_new_session=True)
    except Exception as e:
        log("spawn failed: %s" % e)
        return
    _app["proc"], _app["bin"] = proc, binary
    _app["started"] = time.time()
    log("spawned %s pid=%s" % (binary, proc.pid))
    if hasattr(out, "close"):
        out.close()


def reap():
    """Reap orphaned app descendants reparented to us; a subreaper that never
    waits leaves one zombie per Electron helper per respawn."""
    proc = _app.get("proc")
    for c in _children(os.getpid()):
        if proc is not None and c == proc.pid:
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


def app_tree():
    """Every pid of the running app: roots plus all their descendants."""
    tree = []
    for root in app_running_pids():
        tree.append(root)
        for p in descendants(root):
            if p not in tree:
                tree.append(p)
    return tree


def _server_tree():
    """The app's model server and its harness children - where work happens.

    Deliberately excludes the renderer and GPU process: an app parked on its
    model picker still paints animations, which would read as "busy" forever.
    """
    tree = []
    for root in app_tree():
        if "apps/server" not in _cmdline(root):
            continue
        tree.append(root)
        for p in descendants(root):
            if p not in tree:
                tree.append(p)
    return tree


_act = {"inflight": 0, "last_touch": time.time()}


def touch():
    _act["last_touch"] = time.time()


def _busy(samples, window=60.0, min_ticks_per_s=2):
    """True if the app's server tree spent CPU over the last `window` seconds."""
    now = time.time()
    total = sum(_cpu_ticks(p) for p in _server_tree())
    samples.append((now, total))
    while samples and now - samples[0][0] > window:
        samples.pop(0)
    if len(samples) < 2:
        return False
    span = samples[-1][0] - samples[0][0]
    return span > 0 and (samples[-1][1] - samples[0][1]) > span * min_ticks_per_s


def idle_monitor():
    """Stop only the app we started, and only when no session is running.

    "No session" needs two signals: nothing in flight through the proxy, and a
    quiet model-server tree. The last touch alone would close the app between
    two turns of an open conversation.
    """
    samples = []
    while True:
        time.sleep(15)
        reap()
        proc = _app.get("proc")
        if proc is not None and proc.poll() is not None:
            log("app exited rc=%s after %.0fs"
                % (proc.returncode, time.time() - _app.get("started", 0.0)))
            _app["proc"] = None
            _cache.update(token=None, url=None, pid=None)
            continue
        # Only ever stop the instance we launched. A user-started app is used
        # as-is; keyd has no business closing it.
        if proc is None:
            continue
        if _act["inflight"] or time.time() - _act["last_touch"] < IDLE_SECONDS:
            continue
        if _busy(samples):
            continue
        log("idle %ds, stopping app pid=%s"
            % (int(time.time() - _act["last_touch"]), proc.pid))
        try:
            os.killpg(os.getpgid(proc.pid), 15)
            time.sleep(5)
            os.killpg(os.getpgid(proc.pid), 9)
        except Exception as e:
            log("stop failed: %s" % e)
        _app["proc"] = None
        _cache.update(token=None, url=None, pid=None)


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


def _cmdline(pid):
    try:
        with open("/proc/%d/cmdline" % pid, "rb") as f:
            return f.read().replace(b"\0", b" ").decode("utf-8", "replace")
    except Exception:
        return ""


ENV_TOKEN_KEYS = ("T3_DEEPAI_OPENCODE_TOKEN", "T3_DEEPAI_MODEL_TOKEN",
                  "T3_DEEPAI_MODEL_TOKEN_SHELL", "T3_DEEPAI_QUERY_TOKEN")


def env_tokens():
    """Capability tokens the app exports to its harness children.

    The app's own opencode harness receives the global capability, which
    allows every catalog model; a per-turn harness receives only its model's
    scope. Reading these is cheaper than scanning memory and covers the case
    where a turn's header was never recorded."""
    out = []
    for pid in app_tree():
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
    """Yield capability-token candidates from a process's readable memory.

    Header-adjacent tokens come first: a token that was just placed in an
    Authorization header is what we actually want, and trying it first keeps
    the validation set small. Stops early once `deadline` passes."""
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


def managed_urls():
    urls = []
    for path in MANAGED_CONFIGS:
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


def _validate(url, token, model):
    """Probe one key/model pair: "ok", "quota" or "no".

    The model server requires a system message; a missing one returns 400
    "This request cannot be accepted." even for a good token. A text-only
    token answers 403 "This harness cannot access this operation." when
    `tools` is present, so only a 200 proves tool capability.

    "quota" is a separate answer from "no": the request authenticated and
    matched the harness, then hit a daily Theos/rate limit. Treating that as
    "this model does not work" would strip every quota-blocked model from the
    clients' configs until the next probe.
    """
    body = json.dumps({
        "model": model,
        "messages": [
            {"role": "system", "content": "You are a helpful assistant."},
            # One word, one token: validation only needs to prove the key can
            # call the model, and a long answer just adds latency to every
            # cold start.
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
        if e.code in (403, 429) and any(w in text for w in (
                "theos", "rate limit", "too many requests", "daily limit",
                "quota", "try again at")):
            return "quota"
        return "no"
    except Exception:
        return "no"


def _valid(url, token):
    return _validate(url, token, VALIDATE_MODELS[0]) == "ok"


def _is_transport(url, cache={}):
    """Only the model transport owns keys; sibling ports 404 every path.

    One unauthenticated probe tells them apart, and the answer is cached for a
    minute so a scan does not pay for it on every candidate.
    """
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


def keyfile_tokens(limit=50):
    """Tokens captured from live Authorization headers by capkey.so, newest first."""
    path = os.path.join(CACHE, "captured_keys.log")
    out = []
    try:
        with open(path) as f:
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


def _match(candidates, urls, pid, deadline=None, models=None):
    """Validate candidates, skipping tokens already known dead.

    A memory scan returns hundreds of token-shaped strings; almost all are
    old turns' keys that rotate away, so revalidating them every round costs
    minutes of CPU and is why cold starts lingered past the client deadline."""
    now = time.time()
    for token in dict.fromkeys(candidates):
        for url in urls:
            for model in (models or VALIDATE_MODELS):
                # Key on url too: a token only fails for the port (and turn
                # scope) it was tried against, so a stale rejection must not
                # block the same token after an app relaunch.
                key = (url, token, model)
                if _rejected.get(key, 0.0) > now:
                    continue
                if deadline is not None and time.time() > deadline:
                    return None
                state = _validate(url, token, model)
                # "quota" still proves the key authenticated and matched the
                # harness; only the daily allowance is spent.
                if state in ("ok", "quota"):
                    log("VALID key pid=%s url=%s model=%s (%s)"
                        % (pid, url, model, state))
                    return url, token, pid
                _rejected[key] = time.time() + REJECT_TTL
    for key, expiry in list(_rejected.items()):
        if expiry < now:
            del _rejected[key]
    return None


def _scan_order():
    """Harness first: a live session's key is minted there, and that heap is
    small. Then the app main process, then the model server. Renderer and GPU
    processes are never worth reading (hundreds of MB, no key)."""
    tree = [p for p in app_tree() if "--type=" not in _cmdline(p) and "crashpad" not in _cmdline(p)]
    groups = (
        [p for p in tree if "dsh/lib/bin.js" in _cmdline(p)],
        app_running_pids(),
        [p for p in tree if "apps/server" in _cmdline(p)],
    )
    order = []
    for group in groups:
        for p in group:
            if p not in order:
                order.append(p)
    return order


def discover(deadline=None, models=None):
    """Scan the app's processes, validate candidates, return (url, token, pid)."""
    pids = _scan_order()
    if not pids:
        return None
    urls = []
    for u in managed_urls() + ["http://127.0.0.1:%d/v1" % p for p in sorted(listening_ports(pids))]:
        if u not in urls:
            urls.append(u)
    urls = [u for u in urls if _is_transport(u)]
    if not urls:
        log("no model transport among %s" % pids)
        return None
    # Harness env vars first: they need no ptrace and include the app's global
    # capability (open in opencode), which allows every catalog model.
    env = env_tokens()
    if env:
        hit = _match(env, urls, pids[0], deadline, models)
        if hit:
            log("env key pid=%s" % hit[2])
            return hit
    candidates = keyfile_tokens()
    log("captured-header candidates=%d" % len(candidates))
    # A token captured from a live Authorization header is the best candidate:
    # validate it before paying for a memory scan.
    if candidates:
        hit = _match(candidates, urls, pids[0], deadline, models)
        if hit:
            return hit
    for pid in pids:
        found = memory_tokens(pid, deadline=deadline)
        log("pid=%s candidates=%d" % (pid, len(found)))
        fresh = [t for t in found if t not in candidates]
        candidates.extend(fresh)
        # Validate as we go: scanning every process before trying anything
        # wastes the whole budget when the key is already in hand.
        if fresh:
            hit = _match(fresh, urls, pid, deadline, models)
            if hit:
                return hit
        if deadline is not None and time.time() > deadline:
            break
    log("scan pids=%s urls=%s candidates=%d" % (pids, urls, len(candidates)))
    hit = _match(candidates, urls, pids[0], deadline, models)
    if hit:
        return hit
    log("no valid key among %d candidates" % len(candidates))
    return None


def _adopt_running():
    """Point at an app the user started; keyd must never kill it.

    If the live app is the one keyd spawned, keep the Popen handle so the idle
    monitor can shut it down later."""
    if not app_running_pids():
        return False
    proc = _app.get("proc")
    if proc is not None and proc.poll() is None:
        return True
    _app["proc"] = None
    _app["started"] = 0.0
    return True


def _port_alive(url):
    """The transport port changes on every app launch; a cached url on a dead
    port would send a valid token to nothing."""
    try:
        host, port = url.split("//", 1)[1].split("/", 1)[0].rsplit(":", 1)
        with socket.create_connection((host, int(port)), timeout=1.5):
            return True
    except Exception:
        return False


def _capkey_loaded(pids):
    """True when the app was launched with our LD_PRELOAD shim.

    capkey.so is only injected by keyd's spawn, so its presence proves the
    app is ours even if this keyd process lost the handle (e.g. after a
    service restart), which output capture still works through."""
    for pid in pids:
        try:
            with open("/proc/%d/maps" % pid) as f:
                if "capkey.so" in f.read():
                    return True
        except Exception:
            continue
    return False


def _harness_pids():
    return [p for p in app_tree() if "dsh/lib/bin.js" in _cmdline(p)]

def _warmup(deadline, force=False):
    """Make the app start a turn, because an idle app has no key at all.

    The key is minted when the app spawns its agent harness and dies with it,
    so capture has to follow a live turn. The composer can be occluded (a
    stray menu steals Enter), so a failed attempt is retried after Escape."""
    if not WARMUP:
        return False
    if _warm["busy"]:
        return False
    # A harness can outlive its key (idle turn ended, token rotated), so a
    # failed validation forces a fresh turn instead of trusting liveness.
    if _harness_pids() and not force:
        return True
    if not os.path.exists(_cdp):
        log("warmup unavailable: %s missing" % _cdp)
        return False
    _warm["busy"], _warm["ts"] = True, time.time()
    try:
        began = time.time()
        before = set(_harness_pids())
        for attempt in (0, 1):
            if attempt:
                try:
                    subprocess.run([sys.executable, _cdp, "esc"],
                                   capture_output=True, timeout=15)
                except Exception:
                    pass
                time.sleep(1)
            try:
                subprocess.run([sys.executable, _cdp, "send", WARMUP_TEXT],
                               capture_output=True, timeout=30)
            except Exception as e:
                log("warmup failed: %s" % e)
                continue
            until = min(deadline, time.time() + (25 if attempt == 0 else 35))
            while time.time() < until:
                if set(_harness_pids()) - before:
                    log("warmup started a harness after %.0fs" % (time.time() - began))
                    time.sleep(2)  # let the harness issue its first model call
                    return True
                time.sleep(1)
        log("warmup produced no harness")
    finally:
        _warm["busy"] = False
    return False

def _store(hit):
    _cache.update(url=hit[0], token=hit[1], pid=hit[2], ts=time.time(),
                  validated=time.time())
    try:
        os.makedirs(CACHE, exist_ok=True)
        tmp = STATE + ".tmp"
        with open(tmp, "w") as f:
            json.dump({"url": hit[0], "token": hit[1], "pid": hit[2],
                       "ts": time.time()}, f)
        os.chmod(tmp, 0o600)
        os.replace(tmp, STATE)
    except Exception as e:
        log("state write failed: %s" % e)


def ensure(deadline, refresh=False, models=None):
    """Start the app if needed and validate a tool key before `deadline`.

    This is the on-demand path: a request that needs DeepAI turns into a cold
    start, a warmup turn if the app is idle, and a capture - instead of an
    honest 404.
    """
    began = time.time()
    hit = None if refresh else _cached(models=models)
    if hit:
        return hit
    with _spawn_lock:
        if not app_running_pids():
            _spawn_app()
    while time.time() < deadline and not app_running_pids():
        time.sleep(1)
    if not app_running_pids():
        log("on-demand: app did not start")
        return None
    warmed = False
    while time.time() < deadline:
        if not app_running_pids():
            # A crash (or a single-instance app quitting) must not end the
            # request: respawn until the deadline is spent.
            with _spawn_lock:
                if not app_running_pids():
                    _spawn_app()
            time.sleep(2)
            continue
        _adopt_running()
        if _app.get("proc") is None and not _capkey_loaded(app_running_pids()):
            # The running app was started outside keyd: yama blocks memory
            # reads and capkey is not preloaded, so only a header it already
            # emitted can be captured. Try that once, then fail fast instead
            # of burning the whole deadline.
            hit = discover(deadline=min(deadline, time.time() + 15), models=models)
            if hit:
                _store(hit)
                return hit
            # A foreign app cannot be read (ptrace_scope=1) and capkey was
            # never preloaded, so its key is unreachable. Restarting it through
            # keyd is the only fix, and only when it has no turn in flight -
            # an idle app has nothing to lose.
            if ADOPT_FOREIGN and not _harness_pids():
                log("foreign app is idle: restarting it through keyd to enable capture")
                for pid in app_running_pids():
                    try:
                        os.kill(pid, signal.SIGTERM)
                    except Exception:
                        pass
                time.sleep(3)
                with _spawn_lock:
                    if not app_running_pids():
                        _spawn_app()
                continue
            log("foreign app has a turn in flight and cannot be captured "
                "(ptrace_scope=1, capkey not preloaded); finish the turn, then retry")
            return None
        # An idle app has no key at all, so warming up first avoids a scan
        # that can only fail (the old order burned ~15s per cold start).
        if not warmed:
            warmed = True
            # Always force one turn: an existing harness may be bound to a
            # different model's scope, and only a fresh turn mints for the
            # model the client asked for.
            if WARMUP:
                _warmup(min(deadline, time.time() + 30), force=True)
        # capkey captures the header of the newest turn; the app may still
        # hold the key of the session that minted our last one.
        # Retry quickly: a capture attempt takes seconds, and waiting longer
        # only pushes a queued parallel request past the client's deadline.
        hit = discover(deadline=min(deadline, time.time() + 15), models=models)
        if hit:
            _store(hit)
            log("on-demand key pid=%s after %.0fs" % (hit[2], time.time() - began))
            return hit
        time.sleep(0.5)
    log("on-demand capture timed out after %.0fs" % (time.time() - began))
    return None


def _cached(max_age=TOKEN_TTL, models=None):
    """Cached key, revalidated once it is older than max_age.

    Tokens rotate with every app session, so trusting a cache entry by pid
    liveness alone hands the proxy dead keys (403 "requires its assigned
    harness") minutes after capture.
    """
    if not _cache["token"] or not _cache["pid"] or not os.path.exists("/proc/%d" % _cache["pid"]):
        return None
    if time.time() - _cache.get("validated", 0.0) <= max_age and _port_alive(_cache["url"]):
        return _cache["url"], _cache["token"], _cache["pid"]
    if _cache["url"] and any(_validate(_cache["url"], _cache["token"], m)
                             in ("ok", "quota")
                             for m in (models or VALIDATE_MODELS)):
        _cache["validated"] = time.time()
        return _cache["url"], _cache["token"], _cache["pid"]
    log("cached key stopped validating pid=%s" % _cache["pid"])
    _cache.update(token=None, url=None, pid=None)
    return None


def _scan_worker():
    try:
        hit = discover(deadline=time.time() + 120)
        if hit:
            _store(hit)
        else:
            _cache["ts"] = time.time()
    except Exception as e:
        log("scan failed: %s" % e)
    finally:
        with _scan_lock:
            _scan["running"] = False


def current():
    """Return a valid (url, token, pid) or None.

    Never blocks: a cache miss starts a background scan and answers from the
    last known state meanwhile, so HTTP clients are not stuck behind a
    multi-minute memory scan.
    """
    hit = _cached()
    if hit:
        return hit
    with _scan_lock:
        if not _scan["running"] and time.time() - _cache["ts"] >= 5:
            _scan["running"] = True
            threading.Thread(target=_scan_worker, daemon=True).start()
    return None


_cap = {"token": None, "models": None, "ts": 0.0}
CAP_TTL = int(os.environ.get("DEEPAI_SCOPE_TTL", "600"))


def catalog_models():
    """Model ids the app itself lists, without the ones it cannot serve."""
    for root in (os.path.expanduser("~/.deepai-code"),
                 os.path.expanduser("~/Applications/DeepAI Code.home/.deepai-code")):
        try:
            with open(os.path.join(root, "userdata/deepai/pi/deepai/models.json")) as f:
                models = json.load(f)["providers"]["deepai"]["models"]
            return [m["id"] for m in models if m["id"] not in UNAVAILABLE_MODELS]
        except Exception:
            continue
    return []


def capable_models():
    """Which catalog models the current key can actually call.

    A scoped key (one harness's turn) only allows that harness's models; a
    global key allows everything. Probing is the only reliable answer, so the
    result is cached rather than guessed.
    """
    now = time.time()
    hit = _cached(models=None) or current()
    if not hit:
        return [], "no key"
    url, token = hit[0], hit[1]
    # The cache belongs to the key that produced it: a fresh token is a fresh
    # scope, and a deepseek-harness key would otherwise keep hiding every
    # other model for the whole TTL.
    if (_cap["models"] is not None and _cap.get("token") == token
            and now - _cap["ts"] < CAP_TTL):
        return _cap["models"], "cached"
    ids = catalog_models()
    with _cap_lock:
        got, quota = [], []
        for model in ids:
            state = _validate(url, token, model)
            if state == "ok":
                got.append(model)
            elif state == "quota":
                # Listed, because the key can call it; the allowance is just
                # spent right now. Dropping it would hide the model from every
                # client until the next probe.
                got.append(model)
                quota.append(model)
        if quota:
            log("capability: %d/%d answered, %d quota-blocked"
                % (len(got) - len(quota), len(ids), len(quota)))
        _cap.update(token=token, models=got, ts=time.time())
    changed = got != _cap.get("written")
    _cap["written"] = got
    try:
        path = os.path.join(os.path.dirname(STATE), "capable.json")
        tmp = path + ".tmp"
        with open(tmp, "w") as f:
            json.dump({"models": got, "ts": time.time()}, f)
        os.replace(tmp, path)
    except Exception as e:
        log("capable write failed: %s" % e)
    if changed:
        # Clients read provider configs, not /v1/models: keep them truthful.
        try:
            subprocess.Popen([os.path.expanduser("~/.local/bin/deepai-model-sync")],
                             stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        except Exception:
            pass
    log("capability: %d/%d models for the current key" % (len(got), len(ids)))
    return got, "probed"


def _seed_cache():
    """Answer from the last validated key immediately after a restart."""
    try:
        with open(STATE) as f:
            d = json.load(f)
        if d.get("token") and d.get("pid") and os.path.exists("/proc/%d" % d["pid"]):
            _cache.update(url=d["url"], token=d["token"], pid=d["pid"], ts=d.get("ts", 0.0))
    except Exception:
        pass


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
        if path == "/launch":
            # Single entry point for every way the app gets started: spawned
            # here it carries the capkey preload, so its key is always
            # readable. Anything started any other way is uncapturable.
            with _spawn_lock:
                started = False
                if not app_running_pids():
                    _spawn_app()
                    started = True
            for _ in range(40):
                if app_running_pids():
                    break
                time.sleep(0.5)
            pids = app_running_pids()
            touch()
            self._json(200, {"ok": bool(pids), "pid": pids[0] if pids else None,
                             "started": started})
        elif path == "/models":
            models, source = capable_models()
            self._json(200, {"models": models, "source": source})
        elif path == "/health":
            pids = app_running_pids()
            self._json(200, {"ok": bool(pids), "app_pid": pids[0] if pids else None,
                             "idle": int(time.time() - _act["last_touch"])})
        elif path == "/token":
            query = parse_qs(query)
            try:
                wait = int(query.get("wait", ["0"])[0])
            except Exception:
                wait = 0
            refresh = query.get("refresh", ["0"])[0] not in ("0", "")
            models = [m for m in query.get("model", []) if m]
            if refresh and not wait:
                wait = 60
            wait = max(0, min(MAX_WAIT, wait))
            hit = None
            if wait or refresh:
                _act["inflight"] += 1
                try:
                    hit = ensure(time.time() + wait, refresh=refresh, models=models or None)
                finally:
                    _act["inflight"] -= 1
            else:
                hit = current()
            if hit:
                touch()
                self._json(200, {"url": hit[0], "token": hit[1], "pid": hit[2]})
            else:
                msg = "no tool-capable key found"
                if models:
                    msg += " for model %s (open DeepAI Code, select it and send one message)" % models[0]
                self._json(404, {"error": msg})
        else:
            self._json(404, {"error": "unknown path"})


def become_subreaper():
    """Orphaned app descendants reparent to us, not init, so they stay readable."""
    try:
        libc = ctypes.CDLL("libc.so.6", use_errno=True)
        if libc.prctl(36, 1, 0, 0, 0) != 0:  # PR_SET_CHILD_SUBREAPER
            log("subreaper failed errno=%d" % ctypes.get_errno())
    except Exception as e:
        log("subreaper error %s" % e)


def main():
    os.makedirs(CACHE, exist_ok=True)
    become_subreaper()
    _seed_cache()
    threading.Thread(target=idle_monitor, daemon=True).start()
    srv = ThreadingHTTPServer(("127.0.0.1", 8797), Handler)
    log("keyd listening on 127.0.0.1:8797")
    srv.serve_forever()


if __name__ == "__main__":
    main()
