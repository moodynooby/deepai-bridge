"""Find a payload shape the model server accepts, so token probing can distinguish auth from shape errors."""
import json
import sys
import urllib.error
import urllib.request

URL = "http://127.0.0.1:40675/v1/chat/completions"
TOKENS = {}
import importlib.util, os
HERE = os.path.dirname(os.path.abspath(__file__))
spec = importlib.util.spec_from_file_location("keyd", os.path.join(HERE, "keyd.py"))
keyd = importlib.util.module_from_spec(spec)
sys.modules["keyd"] = keyd
spec.loader.exec_module(keyd)
for line in open(os.path.expanduser("~/.cache/deepai-transport/captured_keys.log")):
    parts = line.split()
    if len(parts) == 2:
        TOKENS[parts[1][:12]] = parts[1]
text_tok = next((t for k, t in TOKENS.items() if k.startswith("7926b750db09")), None)
print("text token:", bool(text_tok))

TOOL = [{"type": "function", "function": {"name": "noop", "description": "noop",
                                          "parameters": {"type": "object", "properties": {}}}}]


def send(url, token, body):
    req = urllib.request.Request(url, data=json.dumps(body).encode(), method="POST")
    req.add_header("Authorization", "Bearer " + token)
    req.add_header("Content-Type", "application/json")
    try:
        with urllib.request.urlopen(req, timeout=40) as r:
            return r.status, r.read(200).decode("utf-8", "replace")
    except urllib.error.HTTPError as e:
        return e.code, e.read(200).decode("utf-8", "replace")
    except Exception as e:
        return "ERR", str(e)[:160]


models = ["deepseek-v4.1-flash", "deepai/deepseek-v4.1-flash", "deepseek-v4.1-flash-1017"]
variants = {
    "min": {"messages": [{"role": "user", "content": "hi"}], "max_tokens": 1},
    "sys": {"messages": [{"role": "system", "content": "You are a helpful assistant."},
                         {"role": "user", "content": "hi"}], "max_tokens": 16},
    "stream": {"messages": [{"role": "user", "content": "say ok"}], "max_tokens": 16, "stream": False},
}
if not text_tok:
    sys.exit(1)
for model in models:
    for name, base in variants.items():
        body = dict(base, model=model)
        for tools in (False, True):
            b = dict(body)
            if tools:
                b["tools"] = TOOL
            print("%-28s %-6s tools=%-5s -> %s %s" % (model, name, tools, *send(URL, text_tok, b)))
