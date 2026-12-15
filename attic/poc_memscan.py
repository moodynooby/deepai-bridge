#!/usr/bin/env python3
"""PoC: prove we can read a descendant's memory and find a 64-hex token."""
import ctypes, os, re, subprocess, sys, time

libc = ctypes.CDLL("libc.so.6", use_errno=True)
libc.process_vm_readv.restype = ctypes.c_ssize_t
libc.process_vm_readv.argtypes = [ctypes.c_int, ctypes.c_void_p, ctypes.c_ulong,
                                  ctypes.c_void_p, ctypes.c_ulong, ctypes.c_ulong]

TOKEN = "a" * 32 + "b" * 32  # 64 hex chars
child = subprocess.Popen([sys.executable, "-c",
                          f"import time; s='{TOKEN}'; time.sleep(30)"])
time.sleep(1.5)
pid = child.pid
print("child pid", pid)

class IOVec(ctypes.Structure):
    _fields_ = [("base", ctypes.c_void_p), ("len", ctypes.c_size_t)]

found = []
buf = ctypes.create_string_buffer(1 << 20)
iov = IOVec(ctypes.cast(buf, ctypes.c_void_p), len(buf))
try:
    with open(f"/proc/{pid}/maps") as f:
        maps = [l.split() for l in f if l.strip()]
    for m in maps:
        if len(m) < 2 or "r" not in m[1]:
            continue
        start, end = (int(x, 16) for x in m[0].split("-"))
        off = start
        while off < end:
            n = min(len(buf), end - off)
            iov.len = n
            got = libc.process_vm_readv(pid, ctypes.byref(iov), 1,
                                        ctypes.byref(IOVec(ctypes.c_void_p(off), n)), 1, 0)
            if got > 0:
                found += re.findall(rb"[0-9a-f]{64}", buf.raw[:got])
            off += n
except Exception as e:
    print("ERR", e)

hits = {h.decode() for h in found}
print("unique 64-hex strings:", len(hits))
print("target found:", TOKEN in hits)
child.kill()
