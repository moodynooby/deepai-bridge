#!/usr/bin/env python3
"""Print the parent chain of a process (default: the dsh agent)."""
import subprocess
import sys


def ppid(pid):
    try:
        with open("/proc/%d/stat" % pid) as f:
            data = f.read()
    except Exception:
        return None
    return int(data.rsplit(")", 1)[1].split()[1])


def cmd(pid):
    try:
        with open("/proc/%d/cmdline" % pid, "rb") as f:
            return f.read().replace(b"\0", b" ").decode("utf-8", "replace")[:80]
    except Exception:
        return "?"


pids = sys.argv[1:]
if not pids:
    out = subprocess.run(["pgrep", "-f", "dsh/lib/bin.js"], capture_output=True, text=True)
    pids = out.stdout.split()[:1]
keyd = subprocess.run(["systemctl", "--user", "show", "-p", "MainPID", "--value", "deepai-keyd"],
                      capture_output=True, text=True).stdout.strip()
print("keyd pid:", keyd)
for start in pids:
    p = int(start)
    while p and p != 1:
        print("  pid %d ppid %s %s" % (p, ppid(p), cmd(p)))
        nxt = ppid(p)
        if not nxt:
            break
        p = nxt
