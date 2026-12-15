# DeepAI Bridge

Local OpenAI-compatible access to the DeepAI Code app's model transport. Clients
(opencode, Hermes, scripts) point at `http://127.0.0.1:8799/v1` or
`http://127.0.0.1:8798/v1` and never see the app, its tokens, or its ports.

```
client ──► 8798 / 8799 ──► keyd.resolve() ──► DeepAI Code loopback model server
                              │
                              └─ owns the app: spawn under capkey.so, warm one
                                 turn, capture the Authorization header, validate,
                                 close when idle
```

Code lives here (`~/Projects/deepai-bridge`, symlinked as
`~/.local/share/deepai-token-watcher` for older references). Runtime evidence
stays in `~/.cache/deepai-transport/`.

## Units

| Unit | Port | Role |
| --- | --- | --- |
| `deepai-keyd.service` | 8797 | On-demand app lifecycle + the only token source. Spawns the app with `capkey.so` preloaded, warms a turn, captures the `Authorization: Bearer` header, validates it, and serves it. |
| `deepai-transport.service` (`~/.local/bin/deepai-transport`) | 8799 | OpenAI-compatible bridge. Resolves `(url, token)` from keyd on every request, relays to the app's loopback model server, aggregates SSE into one `chat.completion` when `stream:false`, filters `/v1/models` to models the current key actually answers. |
| `deepai-tool-proxy.service` (`proxy.py`) | 8798 | Same job with the tool-capability contract: a request carrying `tools` either succeeds with a tool-capable key or returns `503 deepai_tool_key_unavailable`. There is no text-only fallback. |
| `deepai-token-watcher.service` (`watcher.py`) | — | Legacy. Scans process memory for tokens and writes `tool_latest.json`. Nothing reads that file any more; safe to `systemctl --user disable --now deepai-token-watcher`. |

`KillMode=process` on `deepai-keyd.service` is load-bearing: a cgroup kill
SIGTERMs the Electron helpers and Electron answers
`GPU process isn't usable. Goodbye.`

## Endpoints

| URL | Purpose |
| --- | --- |
| `127.0.0.1:8799/v1/models`, `/v1/chat/completions` | Bridge, no state |
| `127.0.0.1:8798/v1/models`, `/v1/chat/completions` | Tool-capability proxy |
| `127.0.0.1:8797/health` | `{ok, app_pid, idle}` |
| `127.0.0.1:8797/token?wait=N&refresh=1&model=ID` | Validated token; `wait` blocks while the app starts |
| `127.0.0.1:8797/models` | Catalog models the current key answers (probed) |
| `127.0.0.1:8797/launch` | Start the app through keyd, no token |
| `POST 127.0.0.1:8797/overload` | `{account, model, action:"mark"\|"clear", message}` — overload cooldown (see below) |

Only apps launched by keyd are capturable (`ptrace_scope=1`). A user-started
app is adopted and restarted only when it is idle — never killed mid-turn.

## Key scope — the one rule that matters

The app mints a fresh transport key per boot, scoped to the harness of the
`providerInstances` instance it starts under (`settings.json →
defaultModelSelection.instanceId`):

| Instance | Key scope | Models |
| --- | --- | --- |
| `deepai` (managed-pi) | transport-wide | whole catalog |
| `deepai-deepseek` | that harness only | deepseek ids |

So keyd rewrites `defaultModelSelection` to `{instanceId: "deepai", model:
["deepai","gpt-6-luna"]}` when the instance needs re-pinning before spawn
(luna is free; the previous pin `glm-5.3` costs 3 Theos/request; original kept as
`settings.json.keyd.bak`; override with `DEEPAI_GLOBAL_INSTANCE` /
`DEEPAI_GLOBAL_MODEL`). Without that pin a cold start silently mints a
deepseek-only key and every other model 403s.

## 403 messages are not interchangeable

| Message | Meaning |
| --- | --- |
| `This model requires its assigned harness.` | Key was minted under a different instance. Re-pin and restart the app. |
| `This harness cannot access this operation.` | Text-only key (`textCapability`) on a request carrying `tools`. Wrong key; never accept it. |
| `Free daily Theos are not available right now.` | Provider quota: account is **empty**. Nothing local to fix — and it is *not* evidence the model is unusable: `_validate` returns `quota`, and quota-blocked models stay in `/v1/models` and in the client configs. The whole account (all models) is marked empty for at least `DEEPAI_QUOTA_MIN_SECONDS` (default 24h; longer if upstream names a later reset), shown as `empty` state in the TUI. |
| Server overloaded (`overload` / `models are under heavy load` wording, or bare `503`/`529`) | Capacity, not quota: `_validate` returns `overloaded` (key still valid). Both proxies exclude that account for the current request and retry the next account; keyd also marks the whole account empty for `DEEPAI_OVERLOAD_SECONDS` (default 24h) so later requests skip it — unless every account is marked, in which case keyd still tries them. Shown as `overload` state in the TUI. |
| `Model transport authentication required.` | Token unknown to this app instance (stale port/token pair). |

## State and evidence

| File | Contents |
| --- | --- |
| `~/.cache/deepai-transport/keyd.log` | Lifecycle, capture, validation |
| `app.log` | The app's own stderr (`GPU`, `zygote`, updater) |
| `captured_keys.log` | Header-captured tokens, mode 0600 |
| `capable.json` | Last probe result, cached per token |
| `requests.jsonl` | Request shapes seen by the proxy |
| `keyd_state.json` | Current `{url, token, pid}` |

## Operating

```bash
# warm/cold key, blocked until the app answers (or fails)
curl -s 'http://127.0.0.1:8797/token?wait=120&model=deepai-cyber'

# restart the daemon without touching the app (KillMode=process)
systemctl --user restart deepai-keyd.service

# after a model-catalog change
~/.local/bin/deepai-model-sync      # regenerates opencode + Hermes configs

# end-to-end through a client, not curl
hermes -z 'Reply with exactly one word: OK' -m deepai-cyber --provider deepai
```

Accounts TUI (`~/.local/bin/deepai-accounts`): `a` add+launch, `l` launch,
`p` pin/unpin, `j/k` move, `q` quit. Desktop launcher (opens the TUI):
`~/.local/share/applications/deepai-accounts.desktop` (source:
`deepai-accounts.desktop` in this repo). The 8799 bridge now lives here as
`transport.py`, symlinked from `~/.local/bin/deepai-transport`.

Idle close: the app keyd started is SIGTERMed after `DEEPAI_IDLE_SECONDS`
(default 600) with no request and no in-flight turn. Tokens die with it.

## Invariants

- Never `pkill -x deepai-code` or `pkill -f deepai-code`: they kill the
  Electron helpers (→ GPU fatal), and `-f` also matches the invoking shell.
  Kill `keyd.app_running_pids()` instead.
- Never pass `--disable-gpu`; the GPU works (Intel UHD 620,
  `/dev/dri/renderD128`, `direct rendering: Yes`). The crash was SIGTERM, not
  hardware.
- Launch shortcuts must go through `~/.local/bin/deepai-code-open` (keyd
  `/launch`). `deepai-desktop-guard.timer` rewrites the desktop entry's `Exec`
  every 5 minutes if the app updater replaces it.
- A token is valid for one `(url, token, model)` triple, not for a model name;
  rejected-token caches carry all three.

## Why it looks like this

`docs/incidents.md` — the crash loop, the X cookie rotation, the "GPU process
isn't usable" misdiagnosis, and the two distinct 403s, each with the rule it
produced.
