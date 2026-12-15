import json, urllib.request, urllib.error

def probe(url, tools):
    payload = {
        "model": "deepseek-v4.1-flash",
        "messages": [
            {"role": "system", "content": "You are a helpful assistant."},
            {"role": "user", "content": "Call the noop tool once, then reply DONE."},
        ],
        "max_tokens": 64,
    }
    if tools:
        payload["tools"] = [{"type": "function", "function": {
            "name": "noop", "description": "do nothing",
            "parameters": {"type": "object", "properties": {}}}}]
    req = urllib.request.Request(url + "/chat/completions",
                                 data=json.dumps(payload).encode(), method="POST")
    req.add_header("Authorization", "Bearer local")
    req.add_header("Content-Type", "application/json")
    try:
        with urllib.request.urlopen(req, timeout=120) as r:
            body = r.read(500)
        return r.status, body
    except urllib.error.HTTPError as e:
        return e.code, e.read(300)
    except Exception as e:
        return "ERR", str(e).encode()

for tools in (False, True):
    code, body = probe("http://127.0.0.1:8798/v1", tools)
    print("proxy tools=%-5s %s %s" % (tools, code, body[:260].decode("utf-8", "replace")))
