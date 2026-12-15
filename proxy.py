#!/usr/bin/env python3
"""Stable local OpenAI-compatible endpoint that upgrades to DeepAI tools.

Plain chat is forwarded to the existing deepai-transport bridge (127.0.0.1:8799).
Requests carrying a `tools` array are forwarded to the tool-capable DeepAI
endpoint captured by deepai-token-watcher, when one is available. Clients keep
one stable base URL: http://127.0.0.1:8798/v1
"""
import http.client
import http.server
import json
import time
import urllib.parse
import urllib.request

KEYD = "http://127.0.0.1:8797/token"
BRIDGE = "http://127.0.0.1:8799"
LISTEN = ("127.0.0.1", 8798)
TIMEOUT = 900


def keyd_upstream(wait=0, refresh=False, model=None):
    """Ask the key daemon for a validated tool-capable key.

    wait>0 blocks while the daemon cold-starts the app, warms it up when idle
    and captures a key; refresh>0 discards the cached one first. This is what
    turns a first request after startup into a slow 200 instead of a silent
    fall back to the tool-less bridge.
    """
    params = []
    if wait:
        params.append("wait=%d" % wait)
    if refresh:
        params.append("refresh=1")
    if model:
        params.append("model=" + urllib.parse.quote(model))
    url = KEYD + ("?" + "&".join(params) if params else "")
    try:
        with urllib.request.urlopen(url, timeout=wait + 10 if wait else 2) as resp:
            state = json.loads(resp.read() or b"{}")
    except Exception:
        return None
    url, token = state.get("url"), state.get("token")
    return (url, token) if url and token else None


def tool_upstream(wait=0, refresh=False, model=None):
    """keyd is the only source of a tool-capable key.

    tool_latest.json was written from the app's text-only capability, which
    every request carrying tools 403s on, so it is never consulted."""
    return keyd_upstream(wait, refresh, model)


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


def split_upstream(url):
    parsed = urllib.parse.urlsplit(url)
    return parsed, (parsed.hostname, parsed.port or 80)


class Handler(http.server.BaseHTTPRequestHandler):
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

    def _read_body(self):
        length = int(self.headers.get("Content-Length") or 0)
        return self.rfile.read(length) if length else None

    def _payload(self, body):
        if not body:
            return {}
        try:
            return json.loads(body)
        except Exception:
            return {}

    def _has_tools(self, body):
        return bool(self._payload(body).get("tools"))

    def _target_path(self, base_url):
        base = urllib.parse.urlsplit(base_url).path.rstrip("/")
        if not base:
            return self.path
        if self.path.startswith(base):
            return self.path
        return base + self.path

    def _relay(self, upstream, token, body, retry_auth=False, aggregate=False):
        """Stream the upstream response. With retry_auth, a 401/403 is handed
        back unread so the caller can refresh the key and try again."""
        parsed = urllib.parse.urlsplit(upstream)
        address = (parsed.hostname, parsed.port or 80)
        path = self._target_path(upstream)
        headers = {}
        for name in ("Content-Type", "Accept"):
            if self.headers.get(name):
                headers[name] = self.headers[name]
        if token:
            headers["Authorization"] = "Bearer " + token
        conn = http.client.HTTPConnection(*address, timeout=TIMEOUT)
        try:
            conn.request("POST" if body is not None else "GET", path, body=body, headers=headers)
            resp = conn.getresponse()
        except Exception:
            conn.close()
            raise
        ctype = resp.getheader("Content-Type") or "application/json"
        if aggregate:
            data = resp.read()
            conn.close()
            if "text/event-stream" in ctype:
                data = _agg_sse(data)
                ctype = "application/json"
            self._write_raw(resp.status, ctype, data)
            return None, None, None
        if retry_auth and resp.status in (401, 403):
            data = resp.read()
            conn.close()
            return resp.status, ctype, data
        self.send_response(resp.status)
        self.send_header("Content-Type", ctype)
        self.send_header("Transfer-Encoding", "chunked")
        self.end_headers()
        try:
            while True:
                chunk = resp.read1(65536)
                if not chunk:
                    break
                self.wfile.write(b"%x\r\n" % len(chunk) + chunk + b"\r\n")
                self.wfile.flush()
            self.wfile.write(b"0\r\n\r\n")
        except (BrokenPipeError, ConnectionResetError):
            pass
        finally:
            conn.close()
        return None, None, None

    def _write_raw(self, status, ctype, data):
        self.send_response(status)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def _forward(self, body):
        payload = self._payload(body)
        want_stream = bool(payload.get("stream"))
        if body is not None and self._has_tools(body):
            live = tool_upstream(wait=90, model=payload.get("model"))
            if live:
                url, token = live
                try:
                    status, ctype, data = self._relay(url, token, body, retry_auth=True,
                                                      aggregate=not want_stream)
                except Exception as exc:
                    self._json(502, {
                        "error": {
                            "message": "DeepAI tool upstream failed: %s" % exc,
                            "type": "deepai_tool_proxy_error",
                        }
                    })
                    return
                # A rotated token is the common failure: the app mints a new
                # one per session, so a stale cache is a 401/403, not an outage.
                if status:
                    fresh = tool_upstream(wait=60, refresh=True,
                                          model=self._payload(body).get("model"))
                    if fresh:
                        try:
                            status, ctype, data = self._relay(fresh[0], fresh[1], body,
                                                              aggregate=not want_stream)
                        except Exception as exc:
                            self._json(502, {
                                "error": {
                                    "message": "DeepAI tool upstream failed after key refresh: %s" % exc,
                                    "type": "deepai_tool_proxy_error",
                                }
                            })
                            return
                    if status:
                        self._write_raw(status, ctype, data)
                    return
                return
        if body is not None and self._has_tools(body):
            # No tool-capable key: fail honestly. Forwarding to the plain
            # bridge here would silently downgrade to the text-only token.
            self._json(503, {
                "error": {
                    "message": ("no tool-capable DeepAI key for model %s (the app "
                                "mints one per turn; send one message in DeepAI Code "
                                "with this model selected)" % payload.get("model")),
                    "type": "deepai_tool_key_unavailable",
                }
            })
            return
        try:
            self._relay(BRIDGE, None, body, aggregate=not want_stream)
        except Exception as exc:
            self._json(502, {
                "error": {
                    "message": "DeepAI bridge failed: %s" % exc,
                    "type": "deepai_tool_proxy_error",
                }
            })

    def do_GET(self):
        self._forward(None)

    def do_POST(self):
        self._forward(self._read_body())


class Server(http.server.ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True


if __name__ == "__main__":
    Server(LISTEN, Handler).serve_forever()
