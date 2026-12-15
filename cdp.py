#!/usr/bin/env python3
"""Minimal CDP driver for the DeepAI Code window.

Usage:
  cdp.py eval '<js expression>'
  cdp.py text
  cdp.py send '<message>'
  cdp.py targets
"""
import json
import sys
import urllib.request

from websockets.sync.client import connect

CDP = "http://127.0.0.1:9222"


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


def main():
    if len(sys.argv) < 2:
        raise SystemExit(__doc__)
    cmd = sys.argv[1]
    s = Session()
    try:
        if cmd == "eval":
            print(json.dumps(s.eval(sys.argv[2]), indent=2)[:8000])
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
            text = sys.argv[2]
            ok = s.eval(
                "(() => {const el=document.querySelector('[contenteditable=\"true\"]');"
                "if(!el) return 'no composer'; el.focus(); return el.className.slice(0,40);})()")
            print("composer:", ok)
            s.call("Input.insertText", text=text)
            s.call("Input.dispatchKeyEvent", type="keyDown", key="Enter",
                   code="Enter", windowsVirtualKeyCode=13, nativeVirtualKeyCode=13)
            s.call("Input.dispatchKeyEvent", type="keyUp", key="Enter",
                   code="Enter", windowsVirtualKeyCode=13, nativeVirtualKeyCode=13)
            print("sent:", text[:80])
        else:
            raise SystemExit(__doc__)
    finally:
        s.close()


if __name__ == "__main__":
    main()
