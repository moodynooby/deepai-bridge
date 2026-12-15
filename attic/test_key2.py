"""Probe each captured token and print raw status/body so the failure class is visible."""
import importlib.util
import json
import os
import sys
import urllib.error
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
spec = importlib.util.spec_from_file_location("keyd", os.path.join(HERE, "keyd.py"))
keyd = importlib.util.module_from_spec(spec)
sys.modules["keyd"] = keyd
spec.loader.exec_module(keyd)

TOOL = [{"type": "function", "function": {"name": "noop", "description": "noop",
                                          "parameters": {"type": "object", "properties": {}}}}]


def probe(url, token, model, tools):
    body = {"model": model, "messages": [{"role": "user", "content": "hi"}], "max_tokens": 1}
    if tools:
        body["tools"] = TOOL
    req = urllib.request.Request(url.rstrip("/") + "/chat/completions",
                                 data=json.dumps(body).encode(), method="POST")
    req.add_header("Authorization", "Bearer " + token)
    req.add_header("Content-Type", "application/json")
    try:
        with urllib.request.urlopen(req, timeout=30) as r:
            return r.status, r.read(300).decode("utf-8", "replace")
    except urllib.error.HTTPError as e:
        return e.code, e.read(300).decode("utf-8", "replace")
    except Exception as e:
        return "ERR", str(e)[:200]


tokens = keyd.keyfile_tokens(20)
seen = set()
urls = []
for pid in keyd.descendants():
    urls.extend(keyd.listening_ports([pid]))
urls.extend(keyd.managed_urls())
urls = [u for u in urls if not (u in seen or seen.add(u))]
for tok in tokens:
    for url in urls:
        for tools in (True, False):
            print("%-14s %-28s tools=%-5s -> %s %s" % (tok[:12], url, tools, *probe(url, tok, "deepseek-v4.1-flash", tools)))
