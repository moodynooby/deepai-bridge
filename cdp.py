#!/usr/bin/env python3
"""Drive the DeepAI Code window.

Uses CDP when the app still exposes it, otherwise falls back to X11 input
(the packaged 0.3.60 app strips --remote-debugging-port).

Usage:
  cdp.py eval '<js expression>'
  cdp.py text
  cdp.py send '<message>'
  cdp.py targets
"""
import ctypes
import ctypes.util
import json
import os
import re
import subprocess
import sys
import time
import urllib.request

from websockets.sync.client import connect

CDP = os.environ.get("DEEPAI_CDP_URL") or (
    "http://127.0.0.1:%s" % os.environ.get("DEEPAI_CDP_PORT", "9222"))


def page_ws():
    with urllib.request.urlopen(CDP + "/json", timeout=10) as r:
        targets = json.load(r)
    for t in targets:
        if t.get("type") == "page":
            return t["webSocketDebuggerUrl"]
    raise SystemExit("no page target")


class Session:
    def __init__(self):
        self.ws = connect(page_ws(), max_size=64 * 1024 * 1024, open_timeout=15)
        self.n = 0

    def call(self, method, **params):
        self.n += 1
        self.ws.send(json.dumps({"id": self.n, "method": method, "params": params}))
        while True:
            msg = json.loads(self.ws.recv(timeout=60))
            if msg.get("id") == self.n:
                if "error" in msg:
                    raise SystemExit("%s: %s" % (method, msg["error"]))
                return msg.get("result", {})

    def eval(self, expr):
        r = self.call("Runtime.evaluate", expression=expr, returnByValue=True,
                      awaitPromise=True, userGesture=True)
        if r.get("exceptionDetails"):
            return {"exception": r["exceptionDetails"].get("text"),
                    "detail": str(r["exceptionDetails"])[:400]}
        return r.get("result", {}).get("value")

    def close(self):
        self.ws.close()


# --------------------------------------------------------------- X11 fallback

class X11:
    def __init__(self):
        self.x11 = ctypes.CDLL("libX11.so.6")
        self.xtst = ctypes.CDLL("libXtst.so.6")
        self.x11.XOpenDisplay.restype = ctypes.c_void_p
        self.x11.XOpenDisplay.argtypes = [ctypes.c_char_p]
        self.x11.XKeysymToKeycode.restype = ctypes.c_uint
        self.x11.XKeysymToKeycode.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
        self.x11.XStringToKeysym.restype = ctypes.c_ulong
        self.x11.XStringToKeysym.argtypes = [ctypes.c_char_p]
        self.x11.XkbKeycodeToKeysym.restype = ctypes.c_ulong
        self.x11.XkbKeycodeToKeysym.argtypes = [
            ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_int]
        self.x11.XDefaultRootWindow.restype = ctypes.c_ulong
        self.x11.XDefaultRootWindow.argtypes = [ctypes.c_void_p]
        self.x11.XInternAtom.restype = ctypes.c_ulong
        self.x11.XInternAtom.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_int]
        self.x11.XSendEvent.argtypes = [
            ctypes.c_void_p, ctypes.c_ulong, ctypes.c_int, ctypes.c_long,
            ctypes.c_void_p]
        self.xtst.XTestFakeKeyEvent.argtypes = [
            ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_ulong]
        self.xtst.XTestFakeMotionEvent.argtypes = [
            ctypes.c_void_p, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_ulong]
        self.xtst.XTestFakeButtonEvent.argtypes = [
            ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_ulong]
        self.dpy = self.x11.XOpenDisplay(None)
        if not self.dpy:
            raise RuntimeError("cannot open X display")

    def flush(self, pause=0.03):
        self.x11.XFlush(self.dpy)
        time.sleep(pause)

    def window_for_pid(self, pid):
        out = subprocess.run(["xwininfo", "-root", "-tree"],
                             capture_output=True, text=True, timeout=5).stdout
        ids = []
        seen = set()
        for line in out.splitlines():
            if "org.deepai.code" not in line and '"DeepAI Code"' not in line:
                continue
            m = re.match(r"\s*(0x[0-9a-fA-F]+)", line)
            if not m:
                continue
            wid = int(m.group(1), 16)
            if wid in seen:
                continue
            seen.add(wid)
            prop = subprocess.run(
                ["xprop", "-id", hex(wid), "_NET_WM_PID"],
                capture_output=True, text=True, timeout=5).stdout
            pm = re.search(r"=\s*(\d+)", prop)
            if pm and int(pm.group(1)) == pid:
                geom = subprocess.run(
                    ["xwininfo", "-id", hex(wid)],
                    capture_output=True, text=True, timeout=5).stdout
                x = int(re.search(r"Absolute upper-left X:\s+(-?\d+)", geom).group(1))
                y = int(re.search(r"Absolute upper-left Y:\s+(-?\d+)", geom).group(1))
                w = int(re.search(r"Width:\s+(\d+)", geom).group(1))
                h = int(re.search(r"Height:\s+(\d+)", geom).group(1))
                # Electron spawns tiny helper windows under the same pid;
                # the real main window is the largest pid-matching one.
                ids.append((wid, x, y, w, h, w * h))
        if ids:
            wid, x, y, w, h, _area = max(ids, key=lambda t: t[5])
            return wid, x, y, w, h
        return None

    def _kwin_activate(self, pid):
        """KWin is the only reliable way to raise/activate a window on this desktop."""
        try:
            cache = os.path.expanduser("~/.cache/deepai-transport/accounts")
            os.makedirs(cache, exist_ok=True)
            path = os.path.join(cache, "activate-%s.js" % pid)
            with open(path, "w") as f:
                f.write(
                    "const list=(typeof workspace.windowList==='function')?"
                    "workspace.windowList():workspace.clientList();"
                    "for(const w of list){if(String(w.pid)===%r){"
                    "if(w.minimized)w.minimized=false;"
                    "workspace.activeWindow=w;}}\n" % str(pid))
            env = dict(os.environ, DISPLAY=os.environ.get("DISPLAY", ":0"))
            subprocess.run(["qdbus6", "org.kde.KWin", "/Scripting", "loadScript",
                            path, "deepai-bridge-activate"],
                           env=env, capture_output=True, timeout=5)
            subprocess.run(["qdbus6", "org.kde.KWin", "/Scripting", "start"],
                           env=env, capture_output=True, timeout=5)
            time.sleep(0.3)
            return True
        except Exception:
            return False

    def focus(self, wid, pid=None):
        if pid is None:
            pid = os.environ.get("DEEPAI_WINDOW_PID")
        if pid and self._kwin_activate(int(pid)):
            return
        self.ewmh_activate(wid)

    def ewmh_activate(self, wid):
        root = self.x11.XDefaultRootWindow(self.dpy)
        atom = self.x11.XInternAtom(self.dpy, b"_NET_ACTIVE_WINDOW", False)
        # EWMH activation: KWin raises/deiconifies and gives this window focus.
        class XClientMessageEvent(ctypes.Structure):
            _fields_ = [
                ("type", ctypes.c_int),
                ("serial", ctypes.c_ulong),
                ("send_event", ctypes.c_int),
                ("display", ctypes.c_void_p),
                ("window", ctypes.c_ulong),
                ("message_type", ctypes.c_ulong),
                ("format", ctypes.c_int),
                ("data", ctypes.c_ulong * 5),
            ]
        ev = XClientMessageEvent()
        ev.type = 33  # ClientMessage
        ev.display = self.dpy
        ev.window = wid
        ev.message_type = atom
        ev.format = 32
        ev.data[0] = 2  # source: pager
        ev.data[1] = 0  # CurrentTime
        self.x11.XSendEvent(self.dpy, root, False,
                            0x180000, ctypes.byref(ev))  # SubstructureRedirect|Notify
        self.x11.XRaiseWindow(self.dpy, wid)
        self.x11.XSetInputFocus(self.dpy, wid, 2, 0)
        self.flush(0.4)

    def click(self, x, y):
        self.xtst.XTestFakeMotionEvent(self.dpy, -1, int(x), int(y), 0)
        self.xtst.XTestFakeButtonEvent(self.dpy, 1, 1, 0)
        self.xtst.XTestFakeButtonEvent(self.dpy, 1, 0, 0)
        self.flush(0.2)

    def key(self, keysym, shift=False):
        code = self.x11.XKeysymToKeycode(self.dpy, keysym)
        if not code:
            return
        shift_code = self.x11.XKeysymToKeycode(self.dpy, 0xFFE1)
        if shift:
            self.xtst.XTestFakeKeyEvent(self.dpy, shift_code, 1, 0)
        self.xtst.XTestFakeKeyEvent(self.dpy, code, 1, 0)
        self.xtst.XTestFakeKeyEvent(self.dpy, code, 0, 0)
        if shift:
            self.xtst.XTestFakeKeyEvent(self.dpy, shift_code, 0, 0)
        self.flush(0.02)

    def type(self, text):
        for ch in text:
            ks = ord(ch) if 0x20 <= ord(ch) <= 0x7E else None
            if ks is None:
                continue
            code = self.x11.XKeysymToKeycode(self.dpy, ks)
            # If the unshifted key does not produce this keysym, use Shift.
            base = self.x11.XkbKeycodeToKeysym(self.dpy, code, 0, 0)
            shift = base != ks
            self.key(ks, shift=shift)

    def send(self, text):
        self.key(0xFF0D)  # Return


def x11_window():
    pid = os.environ.get("DEEPAI_WINDOW_PID")
    if not pid:
        raise SystemExit("DEEPAI_WINDOW_PID not set and CDP unavailable")
    x = X11()
    hit = x.window_for_pid(int(pid))
    if not hit:
        raise SystemExit("no DeepAI Code window for pid %s" % pid)
    return x, hit


def _active_window_id():
    try:
        out = subprocess.run(["xprop", "-root", "_NET_ACTIVE_WINDOW"],
                             capture_output=True, text=True, timeout=5).stdout
        m = re.search(r"0x[0-9a-fA-F]+", out)
        return int(m.group(0), 16) if m else None
    except Exception:
        return None


def _verify_focus(x, wid, pid=None):
    """Focus the DeepAI window and prove it is the active window.

    Warmup text must only ever land in DeepAI Code — never in whatever
    app happens to be focused (OpenCode, a terminal, another account).
    Refuses (types nothing) unless _NET_ACTIVE_WINDOW == wid.
    """
    x.focus(wid, pid)
    for _ in range(10):
        if _active_window_id() == wid:
            return
        time.sleep(0.1)
    # KWin-by-pid activation can silently miss (other desktop, helper
    # window chosen): fall back to direct EWMH activation of this wid.
    try:
        x.ewmh_activate(wid)
    except Exception:
        pass
    for _ in range(20):
        if _active_window_id() == wid:
            return
        time.sleep(0.1)
    raise SystemExit(
        "refused: active window is not DeepAI Code window %s (pid %s); "
        "not typing" % (hex(wid), pid or os.environ.get("DEEPAI_WINDOW_PID")))


def _assert_active(wid):
    if _active_window_id() != wid:
        raise SystemExit(
            "refused: focus left DeepAI Code window %s before typing" % hex(wid))


def x11_drive(cmd, arg=None):
    x, (wid, wx, wy, ww, wh) = x11_window()
    if cmd == "targets":
        print(json.dumps({"title": "DeepAI Code", "window": hex(wid),
                          "pid": os.environ.get("DEEPAI_WINDOW_PID")}))
        return
    if cmd == "esc":
        _verify_focus(x, wid)
        x.key(0xFF1B)
        print("escaped")
        return
    if cmd == "send":
        _verify_focus(x, wid)
        # Activate the composer: centered on the home/new-thread screen,
        # near the bottom in an existing thread.
        cy = (wy + wh // 2 if os.environ.get("DEEPAI_SEND_POS") == "center"
              else wy + wh - 90)
        x.click(wx + ww // 2, cy)
        _assert_active(wid)
        x.type(arg)
        _assert_active(wid)
        x.send(arg)
        print("sent:", (arg or "")[:80])
        return
    raise SystemExit(__doc__)


def main():
    if len(sys.argv) < 2:
        raise SystemExit(__doc__)
    cmd = sys.argv[1]
    arg = sys.argv[2] if len(sys.argv) > 2 else None
    try:
        s = Session()
    except Exception:
        x11_drive(cmd, arg)
        return
    try:
        if cmd == "eval":
            print(json.dumps(s.eval(arg), indent=2)[:8000])
        elif cmd == "text":
            print(s.eval("document.body.innerText") or "")
        elif cmd == "targets":
            print(s.eval("JSON.stringify({title:document.title,href:location.href})"))
        elif cmd == "esc":
            s.call("Input.dispatchKeyEvent", type="keyDown", key="Escape",
                   code="Escape", windowsVirtualKeyCode=27, nativeVirtualKeyCode=27)
            s.call("Input.dispatchKeyEvent", type="keyUp", key="Escape",
                   code="Escape", windowsVirtualKeyCode=27, nativeVirtualKeyCode=27)
            print("escaped")
        elif cmd == "send":
            ok = s.eval(
                "(() => {const el=document.querySelector('[contenteditable=\"true\"]');"
                "if(!el) return 'no composer'; el.focus(); return el.className.slice(0,40);})()")
            print("composer:", ok)
            s.call("Input.insertText", text=arg or "")
            s.call("Input.dispatchKeyEvent", type="keyDown", key="Enter",
                   code="Enter", windowsVirtualKeyCode=13, nativeVirtualKeyCode=13)
            s.call("Input.dispatchKeyEvent", type="keyUp", key="Enter",
                   code="Enter", windowsVirtualKeyCode=13, nativeVirtualKeyCode=13)
            print("sent:", (arg or "")[:80])
        else:
            raise SystemExit(__doc__)
    finally:
        s.close()


if __name__ == "__main__":
    main()
