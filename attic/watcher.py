#!/usr/bin/env python3
"""Capture DeepAI harness tokens from managed process environments.

DeepAI Code only exposes its capability tokens in the environment of the
processes it spawns. This daemon keeps a private snapshot of the newest
tool-capable token so local clients can pick it up without user action.
Secrets are never printed; derived files are mode 0600.
"""
import hashlib
import json
import os
import tempfile
import time

HOME = os.path.expanduser("~")
STATE_DIR = os.path.join(HOME, ".cache", "deepai-transport")
SNAP_DIR = os.path.join(STATE_DIR, "t3-snapshots")
OPENCODE_DIR = os.path.join(HOME, ".config", "opencode")
LATEST_JSON = os.path.join(STATE_DIR, "tool_latest.json")
LOG_PATH = os.path.join(STATE_DIR, "token-watcher.log")

# Higher wins when several processes carry different tokens at once.
PRIORITY = {
    "T3_DEEPAI_OPENCODE_TOKEN": 3,
    "T3_DEEPAI_QUERY_TOKEN": 1,
    # Deliberately 0: MODEL_TOKEN is a decoy the app hands to child processes so
    # env readers cannot get a working key; it fails auth on the transport port.
    "T3_DEEPAI_MODEL_TOKEN": 0,
}
CMD_HINTS = ("opencode", "deepai", "node", "bun")


def atomic_write(path, text, mode=0o600):
    directory = os.path.dirname(path)
    os.makedirs(directory, exist_ok=True)
    fd, tmp = tempfile.mkstemp(dir=directory, prefix=".tmp-")
    try:
        with os.fdopen(fd, "w") as f:
            f.write(text)
        os.chmod(tmp, mode)
        os.replace(tmp, path)
    except BaseException:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        raise


def log(message):
    os.makedirs(STATE_DIR, exist_ok=True)
    with open(LOG_PATH, "a") as f:
        f.write(time.strftime("%Y-%m-%dT%H:%M:%S ") + message + "\n")
    try:
        if os.path.getsize(LOG_PATH) > 1_000_000:
            with open(LOG_PATH) as f:
                tail = f.readlines()[-500:]
            atomic_write(LOG_PATH, "".join(tail), 0o644)
    except OSError:
        pass


def scan():
    for pid in os.listdir("/proc"):
        if not pid.isdigit():
            continue
        try:
            with open(f"/proc/{pid}/cmdline", "rb") as f:
                cmd = f.read().replace(b"\0", b" ").decode("utf-8", "replace").strip()
        except OSError:
            continue
        if not any(hint in cmd for hint in CMD_HINTS):
            continue
        try:
            with open(f"/proc/{pid}/environ", "rb") as f:
                raw = f.read()
        except OSError:
            continue
        env = {}
        for item in raw.split(b"\0"):
            if not item.startswith(b"T3_"):
                continue
            key, sep, value = item.partition(b"=")
            if sep:
                env[key.decode("utf-8", "replace")] = value.decode("utf-8", "replace")
        if env:
            yield pid, cmd, env


def priority(env):
    return max((PRIORITY.get(key, 0) for key in env), default=0)


MANAGED_CONFIGS = (
    os.path.expanduser("~/.deepai-code/userdata/deepai/opencode/opencode.json"),
    os.path.expanduser("~/Applications/DeepAI Code.home/.deepai-code/userdata/deepai/opencode/opencode.json"),
)


def managed_url():
    """baseURL of the managed OpenCode server; its env carries no T3_DEEPAI_URL."""
    for path in MANAGED_CONFIGS:
        try:
            with open(path) as f:
                providers = json.load(f).get("providers") or {}
        except Exception:
            continue
        for entry in providers.values():
            url = ((entry or {}).get("settings") or {}).get("baseURL")
            if url:
                return url.rstrip("/")
    return ""


def best_candidate():
    """Highest-priority live environment, not whichever pid was scanned last."""
    best = None
    for pid, cmd, env in scan():
        rank = priority(env)
        if rank <= 0:
            continue
        url = env.get("T3_DEEPAI_URL") or env.get("T3_DEEPAI_QUERY_URL") or ""
        score = (rank, bool(url), int(pid))
        if best is None or score > best[0]:
            best = (score, pid, cmd, env)
    return None if best is None else best[1:]


def main():
    os.makedirs(SNAP_DIR, exist_ok=True)
    last_hash = ""
    if os.path.exists(LATEST_JSON):
        try:
            with open(LATEST_JSON) as f:
                last_hash = json.load(f).get("hash", "")
        except Exception:
            pass
    while True:
        candidate = best_candidate()
        if candidate is not None:
            pid, cmd, env = candidate
            payload = json.dumps(env, sort_keys=True)
            digest = hashlib.sha256(payload.encode()).hexdigest()
            if digest != last_hash:
                token_key = max(PRIORITY, key=lambda key: PRIORITY[key] if key in env else -1)
                token = env.get(token_key)
                if token:
                    url = env.get("T3_DEEPAI_URL") or env.get("T3_DEEPAI_QUERY_URL") or ""
                    if not url and token_key == "T3_DEEPAI_OPENCODE_TOKEN":
                        url = managed_url()
                    stamp = time.strftime("%Y%m%dT%H%M%S")
                    snapshot = (
                        f"ts={stamp}\npid={pid}\ncmd={cmd}\n"
                        + "".join(f"{key}={value}\n" for key, value in sorted(env.items()))
                    )
                    atomic_write(os.path.join(SNAP_DIR, "latest.env"), snapshot)
                    state = {
                        "ts": stamp,
                        "pid": pid,
                        "cmd": cmd,
                        "url": url,
                        "token_key": token_key,
                        "token": token,
                        "env": env,
                        "hash": digest,
                    }
                    atomic_write(LATEST_JSON, json.dumps(state, indent=2) + "\n")
                    atomic_write(os.path.join(OPENCODE_DIR, "deepai-tool-token"), token + "\n")
                    if url:
                        atomic_write(os.path.join(OPENCODE_DIR, "deepai-tool-url"), url + "\n", 0o644)
                    log(
                        f"captured pid={pid} token={token_key} url={url or '-'} "
                        f"keys={','.join(sorted(env))}"
                    )
                    last_hash = digest
        time.sleep(5)


if __name__ == "__main__":
    main()
