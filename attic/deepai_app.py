#!/usr/bin/env python3
"""Restart DeepAI Code with X11 + CDP + main-process inspector.

Works with both install layouts (AppImage-style binary and .deb /opt layout).
"""
import os
import signal
import subprocess
import sys
import time

HOME = os.path.expanduser("~")
CANDIDATES = [
    os.environ.get("DEEPAI_APP_BIN"),
    os.path.join(HOME, "Applications/DeepAI Code"),
    "/opt/DeepAI Code/deepai-code",
    os.path.join(HOME, ".local/bin/deepai-code"),
]
CANDIDATES = [c for c in CANDIDATES if c and os.path.exists(c)]

LOG = os.path.join(HOME, ".cache/deepai-transport/app-launch.log")


def running_main_pids():
    pids = []
    for entry in os.listdir("/proc"):
        if not entry.isdigit():
            continue
        try:
            cmd = open(f"/proc/{entry}/cmdline", "rb").read().replace(b"\0", b" ").decode(errors="replace")
        except OSError:
            continue
        if "--type=" in cmd:
            continue
        if "deepai-code" in cmd or "Applications/DeepAI Code" in cmd:
            pids.append(int(entry))
    return pids


def stop(pids):
    for sig, wait in ((signal.SIGTERM, 8), (signal.SIGKILL, 3)):
        for pid in pids:
            try:
                os.kill(pid, sig)
            except ProcessLookupError:
                pass
        deadline = time.time() + wait
        while time.time() < deadline and any(os.path.exists(f"/proc/{p}") for p in pids):
            time.sleep(0.2)
        pids = [p for p in pids if os.path.exists(f"/proc/{p}")]
        if not pids:
            return


def main():
    if not CANDIDATES:
        sys.exit("deepai_app: no DeepAI Code binary found")
    binary = CANDIDATES[0]
    pids = running_main_pids()
    if pids:
        stop(pids)
    env = dict(os.environ, DISPLAY=":0", WAYLAND_DISPLAY="", ELECTRON_OZONE_PLATFORM_HINT="x11")
    os.makedirs(os.path.dirname(LOG), exist_ok=True)
    log = open(LOG, "ab")
    proc = subprocess.Popen(
        [binary, "--ozone-platform=x11", "--remote-debugging-port=9222", "--inspect=9230"],
        stdout=log, stderr=log, stdin=subprocess.DEVNULL,
        env=env, start_new_session=True, close_fds=True,
    )
    print(f"launched {binary} pid {proc.pid}")


if __name__ == "__main__":
    main()
