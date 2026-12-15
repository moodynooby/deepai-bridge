#!/usr/bin/env python3
"""Trigger a DeepAI Code agent turn, then ask keyd for a working key.

A fresh turn is what puts the real capability token in memory: the app hands it
to the agent over a pipe, so an idle app has nothing to find.
"""
import json
import subprocess
import sys
import time
import urllib.request

HERE = "/home/manasd/.local/share/deepai-token-watcher"
TEXT = sys.argv[1] if len(sys.argv) > 1 else "say hi"


def agent_pids():
    out = subprocess.run(["pgrep", "-f", "dsh/lib/bin.js"], capture_output=True, text=True)
    return [p for p in out.stdout.split()]


def cdp(*args):
    return subprocess.run([sys.executable, HERE + "/cdp.py", *args],
                          capture_output=True, text=True, cwd=HERE)


print("text:", cdp("text").stdout.strip()[-200:].replace("\n", " "))
print("send:", cdp("send", TEXT).stdout.strip()[:200])
deadline = time.time() + 45
seen = []
while time.time() < deadline:
    seen = agent_pids()
    if seen:
        break
    time.sleep(1)
print("agent pids:", seen)
time.sleep(5)
try:
    with urllib.request.urlopen("http://127.0.0.1:8797/token", timeout=280) as r:
        print("token:", r.read().decode()[:400])
except Exception as e:
    body = getattr(e, "read", lambda: b"")()
    print("token error:", e, body[:300])
