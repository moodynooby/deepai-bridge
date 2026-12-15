"""Try every captured Bearer token against every candidate DeepAI endpoint."""
import importlib.util
import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
spec = importlib.util.spec_from_file_location("keyd", os.path.join(HERE, "keyd.py"))
keyd = importlib.util.module_from_spec(spec)
sys.modules["keyd"] = keyd
spec.loader.exec_module(keyd)

tokens = keyd.keyfile_tokens(20)
pids = keyd.app_running_pids()
print("app pids:", pids)
urls = []
for pid in keyd.descendants():
    urls.extend(keyd.listening_ports([pid]))
urls.extend(keyd.managed_urls())
seen = set()
urls = [u for u in urls if not (u in seen or seen.add(u))]
print("tokens:", len(tokens), "urls:", urls)
for tok in tokens:
    for url in urls:
        for model in keyd.VALIDATE_MODELS:
            ok = keyd._validate(url, tok, model)
            print("  %s %s %s -> %s" % (tok[:12], url, model, ok))
            if ok:
                print("VALID", url, model, tok)
                sys.exit(0)
print("none valid")
