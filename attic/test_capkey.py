#!/usr/bin/env python3
"""Verify capkey.so logs a Bearer token from a child's socket write."""
import http.server
import os
import subprocess
import threading

LOG = "/home/manasd/.cache/deepai-transport/captured_keys.log"


class H(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        self.send_response(200)
        self.send_header("Content-Length", "2")
        self.end_headers()
        self.wfile.write(b"ok")

    def log_message(self, *a):
        pass


srv = http.server.HTTPServer(("127.0.0.1", 0), H)
port = srv.server_address[1]
threading.Thread(target=srv.serve_forever, daemon=True).start()

if os.path.exists(LOG):
    os.truncate(LOG, 0)

code = (
    "const h={Authorization:'Bearer testtoken0123456789abcdef'};\n"
    "fetch('http://127.0.0.1:%d/x',{method:'POST',headers:h,body:'hi'})\n"
    "  .then(r=>r.text()).then(t=>console.log('resp',t));\n" % port
)
env = dict(os.environ, LD_PRELOAD="/home/manasd/.local/share/deepai-token-watcher/capkey.so")
subprocess.run(["node", "-e", code], env=env, check=False, timeout=30)

print("log:", open(LOG).read().strip() if os.path.exists(LOG) else "MISSING")
