import base64, json, sys, urllib.request, urllib.error

CACHE = "/home/manasd/.cache/deepai-transport/captured_keys.log"
URL = sys.argv[1] if len(sys.argv) > 1 else "http://127.0.0.1:40675/v1"

toks = []
for line in open(CACHE):
    p = line.split()
    if len(p) == 2 and p[1] not in toks:
        toks.append(p[1])

for t in toks:
    if t.startswith("eyJ"):
        body = t.split(".")[0]
        body += "=" * (-len(body) % 4)
        try:
            print("JWT:", base64.urlsafe_b64decode(body)[:200])
        except Exception as e:
            print("JWT decode fail", e)

def probe(tok, tools):
    payload = {
        "model": "deepseek-v4.1-flash",
        "messages": [
            {"role": "system", "content": "You are a helpful assistant."},
            {"role": "user", "content": "hi"},
        ],
        "max_tokens": 16,
    }
    if tools:
        payload["tools"] = [{"type": "function", "function": {
            "name": "noop", "description": "noop",
            "parameters": {"type": "object", "properties": {}}}}]
    req = urllib.request.Request(URL + "/chat/completions",
                                 data=json.dumps(payload).encode(), method="POST")
    req.add_header("Authorization", "Bearer " + tok)
    req.add_header("Content-Type", "application/json")
    try:
        with urllib.request.urlopen(req, timeout=60) as r:
            body = r.read(300)
        return r.status, body
    except urllib.error.HTTPError as e:
        return e.code, e.read(300)
    except Exception as e:
        return "ERR", str(e).encode()

for t in toks:
    for tools in (False, True):
        code, body = probe(t, tools)
        print("%-14s tools=%-5s %s %s" % (t[:12], tools, code, body[:160].decode("utf-8", "replace")))
