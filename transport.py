#!/usr/bin/env python3
"""OpenAI-compatible loopback proxy for DeepAI Code's model transport.

DeepAI Code exposes a real OpenAI-compatible endpoint on a random loopback
port, authenticated with an in-memory capability token that is only visible
in the environment of its Pi harness children. This proxy finds that port and
token, then forwards requests to it. It also serves a synthetic /v1/models
list from DeepAI's local model catalog.
"""

import glob
import json
import os
import socket
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

LISTEN = ("127.0.0.1", 8799)
# DeepAI Code's own model gateway rejects bodies over 33,554,432 bytes (32 MiB);
# stay a little under that. Nothing below it truncates: 2 MB probes (≈469k
# prompt tokens) round-tripped intact.
MAX_REQUEST_BYTES = 32_000_000
# Advertise each model's real catalog window (95k-320k tokens). The old flat
# 64k clamp came from a 195.9 KB truncation that no longer reproduces.
DEFAULT_CONTEXT_TOKENS = 128000
HOME = os.path.expanduser("~")
DEEPai_DIRS = [
    os.path.join(HOME, "Applications/DeepAI Code.home/.deepai-code"),
    os.path.join(HOME, ".deepai-code"),
]
UNAVAILABLE_MODELS = {"gpt-6.2-astra"}
APP_CANDIDATES = [
    os.path.join(HOME, "Applications/DeepAI Code"),
    "/opt/DeepAI Code/deepai-code",
]
APP_LOG = os.path.join(HOME, ".cache/deepai-transport/app-launch.log")
REQ_LOG = os.path.join(HOME, ".cache/deepai-transport/requests.jsonl")

_lock = threading.Lock()
_launch_lock = threading.Lock()
_cache = {"url": None, "token": None, "pid": None}


def resolve(force=False):
    with _lock:
        # keyd is the only source: it validates a tool-capable key and can
        # cold-start the app. Env scraping found T3_DEEPAI_TOKEN, which is the
        # text-only capability, and every tool request 403s on it.
        live_url, live_token, _account = _keyd(2)
        if live_url and live_token:
            _cache.update(url=live_url, token=live_token)
            return live_url, live_token
        return None, None


_catalog_cache = {"sig": None, "models": []}


def catalog():
    """Auto-refreshing model catalog.

    Reads each known catalog file; the first one that parses as JSON
    wins. Re-reads a file only when its mtime/size signature changes.
    """
    paths = []
    seen = set()
    for base in DEEPai_DIRS:
        path = os.path.join(base, "userdata/secrets/deepai-model-catalog.bin")
        if path not in seen:
            seen.add(path)
            paths.append(path)
    for path in paths:
        try:
            st = os.stat(path)
        except OSError:
            continue
        sig = (st.st_mtime_ns, st.st_size)
        if _catalog_cache.get("sig") == sig:
            return _catalog_cache["models"]
        try:
            with open(path) as f:
                models = json.load(f).get("models", [])
        except Exception:
            continue
        _catalog_cache.update(sig=sig, models=models)
        return models
    return _decoded_catalog() or _catalog_cache["models"] or _config_models()


def _decoded_catalog():
    """The app writes the decrypted catalog per harness; read display names
    and windows from it so names are not hardcoded slugs."""
    for base in DEEPai_DIRS:
        path = os.path.join(base, "userdata/deepai/pi/deepai/models.json")
        try:
            st = os.stat(path)
            sig = ("decoded", st.st_mtime_ns, st.st_size)
            if _catalog_cache.get("sig") == sig:
                return _catalog_cache["models"]
            with open(path) as f:
                models = json.load(f)["providers"]["deepai"]["models"]
            models = [m for m in models if m.get("id") not in UNAVAILABLE_MODELS]
            _catalog_cache.update(sig=sig, models=models)
            return models
        except Exception:
            continue
    return None


_cap_cache = {"ts": 0.0, "models": None}


def _caps():
    """Models the current key can actually call, from keyd.

    A scoped key only allows its harness's models, so advertising the whole
    catalog makes clients pick models that 403. Cache briefly: probing costs
    one round trip per catalog model."""
    now = time.time()
    if now - _cap_cache["ts"] < 60:
        return _cap_cache["models"]
    models = None
    try:
        with urllib.request.urlopen("http://127.0.0.1:8797/models", timeout=180) as r:
            data = json.loads(r.read() or b"{}")
        if data.get("source") != "no key" and data.get("models"):
            models = set(data["models"])
    except Exception:
        models = None
    _cap_cache.update(ts=now, models=models)
    return models


def _config_models():
    """Fallback list: the app catalog is encrypted, so an empty /v1/models
    made clients that discover models mark the provider unavailable."""
    try:
        with open(os.path.join(HOME, ".config/opencode/opencode.json")) as f:
            data = json.load(f)
        entries = ((data.get("providers") or {}).get("deepai") or {}).get("models") or {}
        return [{"id": name, "name": name,
                 "context_window": (spec.get("limit") or {}).get("context", DEFAULT_CONTEXT_TOKENS)}
                for name, spec in entries.items()]
    except Exception:
        return []


def _app_running():
    for p in glob.glob("/proc/[0-9]*/cmdline"):
        try:
            cmd = open(p, "rb").read().replace(b"\0", b" ").decode("utf-8", "replace")
        except Exception:
            continue
        if "Applications/DeepAI Code" in cmd or "/opt/DeepAI Code/deepai-code" in cmd:
            if "app.asar/node_modules" not in cmd and "--type=" not in cmd:
                return True
    return False


def _port_alive(url):
    try:
        u = urllib.parse.urlparse(url)
        with socket.create_connection((u.hostname, u.port or 80), timeout=1.5):
            return True
    except Exception:
        return False


KEYD_URL = "http://127.0.0.1:8797/token"
KEYD_QUOTA = "http://127.0.0.1:8797/quota"
KEYD_OVERLOAD = "http://127.0.0.1:8797/overload"
# Below opencode-auto-resume's 180s chunk timeout (see proxy.py).
WAIT = int(os.environ.get("DEEPAI_KEYD_WAIT", "120"))
QUOTA_WORDS = ("theos", "rate limit", "too many requests", "daily limit",
               "quota", "try again at")
OVERLOAD_WORDS = ("overload", "heavy load", "at capacity", "no capacity",
                  "capacity exceeded", "servers are busy", "server is busy",
                  "high demand", "temporarily unavailable", "try again later")


def _keyd(wait, refresh=False, model=None, exclude=None, account=None):
    """Borrow keyd's on-demand cold start from the account pool."""
    params = []
    if wait:
        params.append("wait=%d" % wait)
    if refresh:
        params.append("refresh=1")
    if model:
        params.append("model=" + urllib.parse.quote(model))
    if exclude:
        params.append("exclude=" + urllib.parse.quote(",".join(exclude)))
    if account:
        params.append("account=" + urllib.parse.quote(account))
    try:
        target = KEYD_URL + ("?" + "&".join(params) if params else "")
        with urllib.request.urlopen(target, timeout=(wait + 10) if wait else 2) as resp:
            state = json.loads(resp.read() or b"{}")
        if state.get("url") and state.get("token"):
            return state["url"], state["token"], state.get("account") or "default"
    except Exception:
        pass
    return None, None, None


def _ensure(wait, model=None):
    """Only keyd may cold-start the app.

    Launched from here the app gets no capkey preload, so its key is
    unreadable (ptrace_scope=1) and every later request 503s."""
    return _keyd(wait, model=model)


def _is_overload(status, data):
    if status in (503, 529):
        return True
    text = (data or b"").decode("utf-8", "replace").lower()
    return any(w in text for w in OVERLOAD_WORDS)


def _mark_overload(account, model, data):
    msg = (data or b"").decode("utf-8", "replace")[:280]
    body = json.dumps({"account": account, "model": model,
                       "action": "mark", "message": msg}).encode()
    req = urllib.request.Request(KEYD_OVERLOAD, data=body, method="POST")
    req.add_header("Content-Type", "application/json")
    try:
        with urllib.request.urlopen(req, timeout=5):
            pass
    except Exception:
        pass


def _is_quota(status, data):
    if status not in (403, 429):
        return False
    text = (data or b"").decode("utf-8", "replace").lower()
    return any(w in text for w in QUOTA_WORDS)


def _mark_quota(account, model, data):
    msg = (data or b"").decode("utf-8", "replace")[:280]
    body = json.dumps({"account": account, "model": model,
                       "action": "mark", "message": msg}).encode()
    req = urllib.request.Request(KEYD_QUOTA, data=body, method="POST")
    req.add_header("Content-Type", "application/json")
    try:
        with urllib.request.urlopen(req, timeout=5):
            pass
    except Exception:
        pass


def _join(url, path):
    """keyd hands back a baseURL ending in /v1; don't send /v1/v1/..."""
    base = url.rstrip("/")
    if base.endswith("/v1") and path.startswith("/v1"):
        base = base[:-3]
    return base + path


def _launch_app():
    with _launch_lock:
        if _app_running():
            return False
        for exe in APP_CANDIDATES:
            if not os.path.exists(exe):
                continue
            try:
                os.makedirs(os.path.dirname(APP_LOG), exist_ok=True)
                log = open(APP_LOG, "ab")
                subprocess.Popen([exe], stdout=log, stderr=log, stdin=subprocess.DEVNULL,
                                 start_new_session=True, close_fds=True)
                sys.stderr.write("deepai-transport: launched %s\n" % exe)
                return True
            except Exception as e:
                sys.stderr.write("deepai-transport: failed to launch %s: %s\n" % (exe, e))
        return False


def _wait_transport(deadline):
    while time.time() < deadline:
        url, token = resolve(force=True)
        if url and token and _port_alive(url):
            return url, token
        time.sleep(1)
    return None, None


def _agg_sse(raw):
    """Collapse an SSE completion stream into one chat.completion object."""
    ids, content, reasoning = [], [], []
    calls, model, created, finish, usage = {}, None, None, None, None
    for line in raw.split(b"\n"):
        line = line.strip()
        if not line.startswith(b"data:"):
            continue
        payload = line[5:].strip()
        if payload in (b"[DONE]", b""):
            continue
        try:
            chunk = json.loads(payload)
        except Exception:
            continue
        if not isinstance(chunk, dict):
            continue
        if chunk.get("id"):
            ids.append(chunk["id"])
        model = chunk.get("model", model)
        created = chunk.get("created", created)
        usage = chunk.get("usage") or usage
        for choice in chunk.get("choices") or []:
            delta = choice.get("delta") or {}
            if delta.get("content"):
                content.append(delta["content"])
            if delta.get("reasoning_content"):
                reasoning.append(delta["reasoning_content"])
            for call in delta.get("tool_calls") or []:
                slot = calls.setdefault(call.get("index", 0), {
                    "id": None, "type": "function",
                    "function": {"name": "", "arguments": ""}})
                if call.get("id"):
                    slot["id"] = call["id"]
                fn = call.get("function") or {}
                slot["function"]["name"] += fn.get("name") or ""
                slot["function"]["arguments"] += fn.get("arguments") or ""
            if choice.get("finish_reason"):
                finish = choice["finish_reason"] or finish
    message = {"role": "assistant", "content": "".join(content) or None}
    if reasoning:
        message["reasoning_content"] = "".join(reasoning)
    if calls:
        message["tool_calls"] = [calls[i] for i in sorted(calls)]
    out = {
        "id": ids[0] if ids else "chatcmpl-local",
        "object": "chat.completion",
        "created": created or int(time.time()),
        "model": model,
        "choices": [{"index": 0, "message": message,
                     "finish_reason": finish or "stop"}],
    }
    if usage:
        out["usage"] = usage
    return json.dumps(out).encode()


def _log_request(handler, payload, stream, body_len=0):
    try:
        msgs = payload.get("messages") or []
        roles = [m.get("role") for m in msgs if isinstance(m, dict)]
        chars = sum(len(str(m.get("content") or "")) for m in msgs if isinstance(m, dict))
        last = msgs[-1] if msgs else {}
        tools = payload.get("tools") or []
        tool_sizes = {}
        for t in tools:
            try:
                name = ((t.get("function") or {}).get("name")) or "?"
                tool_sizes[name] = len(json.dumps(t))
            except Exception:
                pass
        system_bytes = sum(len(str(m.get("content") or "")) for m in msgs
                           if isinstance(m, dict) and m.get("role") == "system")
        rec = {
            "ts": time.strftime("%Y-%m-%dT%H:%M:%S"),
            "model": payload.get("model"),
            "stream": stream,
            "n_messages": len(msgs),
            "roles": roles,
            "chars": chars,
            "body_bytes": body_len,
            "tools": len(payload.get("tools") or []),
            "tool_schema_bytes": sum(tool_sizes.values()),
            "tool_sizes": tool_sizes,
            "system_bytes": system_bytes,
            "approx_tokens": chars // 4,
            "system": next((str(m.get("content"))[:160] for m in msgs if isinstance(m, dict) and m.get("role") == "system"), None),
            "last_role": last.get("role") if isinstance(last, dict) else None,
            "last_msg": str(last.get("content") or "")[:200] if isinstance(last, dict) else None,
            "headers": {k: v for k, v in handler.headers.items() if k.lower() in ("user-agent", "x-session-id", "x-hermes-session", "x-request-id")},
        }
        os.makedirs(os.path.dirname(REQ_LOG), exist_ok=True)
        with open(REQ_LOG, "a") as f:
            f.write(json.dumps(rec) + "\n")
    except Exception as e:
        sys.stderr.write("deepai-transport: log failed: %s\n" % e)


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):
        sys.stderr.write("deepai-transport: " + (fmt % args) + "\n")

    def _json(self, code, obj, extra_headers=None):
        body = json.dumps(obj).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        if extra_headers:
            for k, v in extra_headers.items():
                self.send_header(k, v)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def _err(self, code, message):
        self._json(code, {"error": {"message": message, "type": "deepai_transport_error"}})

    def do_GET(self):
        if self.path.rstrip("/") in ("/v1/models", "/models"):
            allowed = _caps()
            models = [
                {"id": m["id"], "object": "model", "created": 0, "owned_by": "deepai",
                 "name": m.get("name") or m["id"],
                 "context_length": int(m.get("contextWindow") or m.get("context_window") or DEFAULT_CONTEXT_TOKENS)}
                for m in catalog()
                if allowed is None or m["id"] in allowed
            ]
            self._json(200, {"object": "list", "data": models}, extra_headers={"Cache-Control": "no-store"})
        elif self.path.rstrip("/") in ("/health", "/v1/health"):
            url, _ = resolve()
            self._json(200, {"ok": bool(url), "upstream": url})
        else:
            self._err(404, "unsupported path " + self.path)

    def do_POST(self):
        length = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(length) if length else b""
        if self.path.rstrip("/") not in ("/v1/chat/completions", "/v1/responses"):
            self._err(404, "unsupported path " + self.path)
            return
        payload = {}
        try:
            payload = json.loads(body or b"{}")
        except Exception:
            pass
        stream = bool(payload.get("stream"))
        _log_request(self, payload, stream, len(body))

        # Guard only against the app gateway's own 32 MiB body cap.
        if len(body) > MAX_REQUEST_BYTES:
            self._json(400, {
                "error": {
                    "message": "This conversation exceeds the context window. Compact it to continue.",
                    "type": "context_length_exceeded",
                    "code": "context_length_exceeded",
                }
            })
            return

        model = payload.get("model")
        exclude = []
        refreshed = set()
        conn_retried = set()
        last = None
        last_error = "DeepAI Code transport unavailable"
        for _ in range(32):
            url, token, account = _keyd(WAIT, model=model, exclude=exclude)
            if not url or not token:
                break
            current = (url, token, account)
            retry_pool = False
            while True:
                url, token, account = current
                req = urllib.request.Request(_join(url, self.path), data=body, method="POST")
                req.add_header("Authorization", "Bearer " + token)
                rc = self.headers.get("Content-Type") or "application/json"
                req.add_header("Content-Type", rc)
                if self.headers.get("Accept"):
                    req.add_header("Accept", self.headers["Accept"])
                try:
                    resp = urllib.request.urlopen(req, timeout=900)
                except urllib.error.HTTPError as e:
                    data = e.read()
                    ctype = e.headers.get("Content-Type") or "application/json"
                    if _is_overload(e.code, data):
                        _mark_overload(account, model, data)
                        exclude.append(account)
                        last = (e.code, ctype, data)
                        retry_pool = True
                        break
                    if _is_quota(e.code, data):
                        _mark_quota(account, model, data)
                        exclude.append(account)
                        last = (e.code, ctype, data)
                        retry_pool = True
                        break
                    if e.code in (401, 403) and account not in refreshed:
                        # Key rotated with the app's session: ask keyd for a
                        # fresh capture for the same account.
                        refreshed.add(account)
                        fresh = _keyd(WAIT, refresh=True, model=model, account=account)
                        if fresh[0]:
                            current = fresh
                            continue
                    self.send_response(e.code)
                    self.send_header("Content-Type", ctype)
                    self.send_header("Content-Length", str(len(data)))
                    self.end_headers()
                    self.wfile.write(data)
                    return
                except Exception as e:
                    last_error = str(e)
                    if account not in conn_retried and (
                            "Connection refused" in str(e)
                            or isinstance(e, (ConnectionRefusedError, ConnectionResetError))):
                        conn_retried.add(account)
                        fresh = _keyd(WAIT, refresh=True, model=model, account=account)
                        if fresh[0]:
                            current = fresh
                            continue
                    self._err(502, "upstream error: %s" % e)
                    return

                ctype = resp.headers.get("Content-Type") or "application/json"
                if stream and "text/event-stream" in ctype:
                    self.send_response(resp.status)
                    self.send_header("Content-Type", ctype)
                    self.send_header("Cache-Control", "no-cache")
                    self.send_header("Transfer-Encoding", "chunked")
                    self.end_headers()
                    try:
                        while True:
                            line = resp.readline()
                            if not line:
                                break
                            self.wfile.write(b"%x\r\n%s\r\n" % (len(line), line))
                            self.wfile.flush()
                        self.wfile.write(b"0\r\n\r\n")
                        self.wfile.flush()
                    except Exception:
                        pass
                    return
                data = resp.read()
                # The app answers every request as an event stream, so a
                # stream:false client would receive SSE it cannot parse.
                if not stream and "text/event-stream" in ctype:
                    data = _agg_sse(data)
                    ctype = "application/json"
                self.send_response(resp.status)
                self.send_header("Content-Type", ctype)
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)
                return
            if not retry_pool:
                break

        if last:
            self.send_response(last[0])
            self.send_header("Content-Type", last[1])
            self.send_header("Content-Length", str(len(last[2])))
            self.end_headers()
            self.wfile.write(last[2])
            return
        self._err(503, "DeepAI Code transport unavailable after retry: " + last_error)


def main():
    srv = ThreadingHTTPServer(LISTEN, Handler)
    sys.stderr.write("deepai-transport listening on http://%s:%s/v1\n" % LISTEN)
    srv.serve_forever()


if __name__ == "__main__":
    main()
