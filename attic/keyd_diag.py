#!/usr/bin/env python3
"""Diagnose where DeepAI capability strings live in descendant memory."""
import ctypes
import json
import os
import re
import sys
import time

HEX = re.compile(rb"[0-9a-f]{64}")
B64 = re.compile(rb"[A-Za-z0-9_-]{43}")
CHUNK = 1 << 20

libc = ctypes.CDLL("libc.so.6", use_errno=True)
_process_vm_readv = libc.process_vm_readv
_process_vm_readv.restype = ctypes.c_ssize_t


class IOVec(ctypes.Structure):
    _fields_ = [("base", ctypes.c_void_p), ("len", ctypes.c_size_t)]


def descendants():
    kids = {}
    for entry in os.listdir("/proc"):
        if not entry.isdigit():
            continue
        try:
            with open("/proc/%s/stat" % entry, "rb") as f:
                stat = f.read()
            ppid = int(stat[stat.rindex(b")") + 2:].split()[1])
        except Exception:
            continue
        kids.setdefault(ppid, []).append(int(entry))
    out, stack = [], [os.getpid()]
    while stack:
        for c in kids.get(stack.pop(), []):
            out.append(c)
            stack.append(c)
    return out


def regions(pid):
    out = []
    try:
        with open("/proc/%d/maps" % pid) as f:
            for line in f:
                parts = line.split()
                if len(parts) < 2 or "r" not in parts[1]:
                    continue
                if parts[1].startswith("r-x"):
                    continue
                lo, hi = parts[0].split("-")
                out.append((int(lo, 16), int(hi, 16), parts[-1] if len(parts) > 5 else ""))
    except Exception:
        return []
    return out


def read(pid, addr, n):
    buf = ctypes.create_string_buffer(n)
    local = IOVec(ctypes.cast(buf, ctypes.c_void_p), n)
    remote = IOVec(ctypes.c_void_p(addr), n)
    got = _process_vm_readv(pid, ctypes.byref(local), 1, ctypes.byref(remote), 1, 0)
    if got <= 0:
        return b""
    return buf.raw[:got]


def cmdline(pid):
    try:
        with open("/proc/%d/cmdline" % pid, "rb") as f:
            return f.read().replace(b"\0", b" ").decode("utf-8", "replace")[:80]
    except Exception:
        return "?"


def main():
    needle_hex = sys.argv[1].encode() if len(sys.argv) > 1 else b""
    total_hex, total_b64 = set(), set()
    for pid in descendants():
        cmd = cmdline(pid)
        if "deepai-code" not in cmd and "bin.js" not in cmd and "opencode" not in cmd:
            continue
        t0 = time.time()
        hexes, b64s = set(), set()
        found_needle = False
        for lo, hi, path in regions(pid):
            addr = lo
            while addr < hi:
                n = min(CHUNK, hi - addr)
                data = read(pid, addr, n)
                addr += n
                if not data:
                    continue
                for m in HEX.finditer(data):
                    hexes.add(m.group())
                if needle_hex and needle_hex in data:
                    found_needle = True
                for m in B64.finditer(data):
                    if m.group().startswith(b"T3_"):
                        continue
                    b64s.add(m.group())
        total_hex |= hexes
        total_b64 |= b64s
        print("pid=%d hex=%d b64=%d decoy=%s %.1fs %s" % (
            pid, len(hexes), len(b64s), found_needle, time.time() - t0, cmd))
    print("unique hex=%d b64=%d" % (len(total_hex), len(total_b64)))


if __name__ == "__main__":
    main()
