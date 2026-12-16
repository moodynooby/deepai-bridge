# deepai-bridge

Direct OpenAI-compatible bridge to DeepAI upstream. Replaces the Python
`keyd.py` + `transport.py` + `proxy.py` stack: no vendor app process, no
Electron, no CDP warmup, no token capture shim.
Old vs new approach, and a from-scratch reproduction spec for the legacy
Python stack: [`docs/approach.md`](docs/approach.md). Operational lessons:
[`docs/incidents.md`](docs/incidents.md).

## How it works

```
client ──► deepai-bridge (127.0.0.1) ──► https://api2.deepai.org/deepai_code/*
                │
                └─ per-account Api-Key from DAS1 secret
                   (~/.local/share/deepai-accounts/*/home/userdata/secrets/deepai-account.bin
                    + legacy ~/.deepai-code/... "default")
```

- Auth upstream: header `api-key: <DAS1 apiKey>` plus lane header
  `X-DeepAI-Code-Theos: 10` (accepted range currently 1..=10; missing/wrong
  → `426 lane_version_unsupported`). Override with `DEEPAI_LANE`.
- Catalog: `GET /deepai_code/models` (cached 300 s), served at `/v1/models`
  with bare upstream ids (matches existing client configs). `gpt-6.2-astra`
  filtered out, as before.
- Chat: `POST /v1/chat/completions` forwards body with model prefix
  `deepai/` stripped, tools/stream untouched. SSE streamed through when
  `stream:true`; SSE aggregated to one `chat.completion` when upstream
  streams but client asked `stream:false`.
- Parallel streams: one in-flight request per account; a new request prefers a
  free account (round-robin, pin first) and queues for the first freed account
  if all healthy accounts are busy (`DEEPAI_QUEUE_TIMEOUT_SECONDS`, default
  300; `0` = fail immediately with `409 session_busy`). The account slot is
  held until the response body finishes or is dropped.
- Failover: accounts tried round-robin; quota (403/429 + quota words),
  overload (503/529 or overload words), `409 session_busy`, and `400
  model_not_found` ("not available on this endpoint") responses retry/wait for
  the next account. Model entitlement is per account, so a missing model skips
  that (account, model) pair for `DEEPAI_MODEL_DENY_SECONDS` (default 3600)
  without benching the account for models it does serve. If every account
  answers `model_not_found` (or is already skipped for that model), the request
  is retried once with `DEEPAI_FALLBACK_MODEL` (default `deepseek-v4.1-flash`;
  empty disables) and logged with `fallback_model`; the upstream answer for the
  fallback model is returned. If the fallback is missing too, the last upstream
  400 passes through (or a 400 `model_not_found` when all were skipped). Other
  errors pass through unchanged.
- Account health state (ported from keyd, persisted to
  `~/.cache/deepai-transport/rust-bridge-state.json`, `BRIDGE_STATE_FILE`
  overrides): quota mark benches ≥24h (or parsed reset time if later),
  overload first hit 12h / repeat 6h (`DEEPAI_QUOTA_MIN_SECONDS`,
  `DEEPAI_OVERLOAD_FIRST_SECONDS`, `DEEPAI_OVERLOAD_REPEAT_SECONDS`);
  success clears state+strikes. Marked accounts are deprioritized unless
  all are marked. Exposed per-account on `/health` as `account_detail`
  (label, username, state, until, strikes, last_error, last_ok).
- Strict-tools mode (`BRIDGE_STRICT_TOOLS=1`): tools request with no
  accounts → `503 deepai_tool_key_unavailable` (8798 contract).

Verified live (2026-12-16): plain chat, forced tool call (stream and
non-stream), tool-result round-trip, opencode client end-to-end, models
listing. Models checked direct: gpt-6-luna, deepai-cyber, muse-ember.

## Run

```bash
cargo build --release
BRIDGE_ADDR=127.0.0.1:8899 ./target/release/deepai-bridge
```

Env: `BRIDGE_ADDR` (default `127.0.0.1:8899`), `DEEPAI_ACCOUNTS_DIR`
(default `~/.local/share/deepai-accounts`), `DEEPAI_LANE` (default `10`),
`BRIDGE_STRICT_TOOLS` (`1` for the 8798 instance), `BRIDGE_PIN_FILE`
(default `~/.cache/deepai-transport/rust-bridge-pin.txt`; contents = label
tried first among healthy accounts, loaded at startup, shown in `/health`
as `pin`), `DEEPAI_QUEUE_TIMEOUT_SECONDS` (default `300`; how long a request
waits when all healthy accounts have an in-flight request; `0` disables
waiting), `DEEPAI_MODEL_DENY_SECONDS` (default `3600`; how long an account
that answered `model_not_found` for a model is skipped for that model),
`DEEPAI_FALLBACK_MODEL` (default `deepseek-v4.1-flash`; retried once when all
accounts lack the requested model; empty disables), `DEEPAI_UPSTREAM` (default `https://api2.deepai.org`; point it at
a fake server to replay failures), `BRIDGE_LOG_FILE` (default
`~/.cache/deepai-transport/bridge-<port>.jsonl`, one per service because each
rotates independently; `BRIDGE_LOG=0` disables).

## Request log

One JSONL line per request plus one per streamed response, with per-account
attempts (`label`, status, class `ok|quota|overload|session_busy|model_missing|
passthrough|skipped_marked|skipped_model_missing|transport_error`, ms, body snippet), tool names the client
offered, `finish_reason`, emitted `tool_calls` (+`tool_calls_n`), `tool_outcome` (`emitted|silent|no_response|stream_error|aborted`), usage, status, latency, error.
This is what turns a silent 400 / dead-key 401 / "the model never called my
tool" into a single `jq` query. Rotates at 10 MB to `…jsonl.1`.

Streamed responses get a `stream_end` line with `completed`/`aborted`/
`stream_error` (in-band SSE error events are parsed, not just counted).
`context_exceeded` is set whenever the bridge or upstream rejects on context/
token limits, so "agent lost its context" is one `jq` filter. `catalog_stale`
marks a stale-cache 200, `all_marked` a request that skipped every account.
Non-request failures (bad account secret, state-file write) are `kind:"bridge"`
lines; requests rejected before a handler are `route:"unhandled"`.

Bodies are **off by default**: a chat body is the whole conversation,
including tool results (file contents, command output). `BRIDGE_LOG_BODIES=1`
adds redacted request/response bodies capped at 64 KiB. `api-key` is header-only
and never written.

Endpoints: `/health`, `/v1/health`, `/v1/models`, `/v1/models/{id}`,
`/v1/chat/completions`. (`/v1/responses` not yet implemented — Python
transport forwarded it to the app gateway; no current local client uses it.)
Body limit: axum default limit disabled, handler enforces 32 MB
(`context_length_exceeded` semantics, as Python transport).

## Cutover status: DONE (2026-12-16)

- `deepai-transport.service` → binary on `127.0.0.1:8799` (strict off)
- `deepai-tool-proxy.service` → binary on `127.0.0.1:8798` (`BRIDGE_STRICT_TOOLS=1`)
- `deepai-keyd.service` → removed (8797 closed). Legacy Python source removed
  from working tree (2026-12-16); pre-Rust versions live in git commit
  `5863b6d98c6c1fe38423f7eb783b9b39a50e2802` at repo root (note: that commit
  predates Dec-15 uncommitted tweaks, which were discarded with removal);
  installed legacy leftovers also
  removed: keyd/guard units + all `*.pre-rust.bak` backups, `deepai-transport`
  symlink, `deepai-code-open`/`deepai-desktop-guard` scripts (vendor desktop
  entry now execs the app binary directly), stale cache state/logs
  (`accounts.json`, `capable.json`, `quota.json`, `overload.json`,
  `keyd_state.json`, `captured_keys.log`, `keyd.log`, `requests.jsonl`).
  Kept: `deepai-model-sync` timer (syncs Hermes model list from the vendor
  app's own `models.json`; without `capable.json` it no longer filters).
- Binary installed at `~/.local/bin/deepai-bridge`.
- `deepai-accounts` is now the egui app below (old Python TUI at
  `5863b6d:tui.py`).

Rollback: recover source with
`git checkout 5863b6d -- keyd.py proxy.py transport.py cdp.py tui.py capkey.c capkey.so`
(units/backups are gone — recreate user units by hand; ExecStart lines are in
git history / old README text): `keyd.py` on 8797, `transport.py` on 8799,
`proxy.py` on 8798, symlink `~/.local/bin/deepai-transport → ../transport.py`,
then
`systemctl --user daemon-reload && systemctl --user enable --now deepai-keyd.service`.

## Accounts app (`deepai-accounts`, egui desktop window)

Second binary in this crate (`src/bin/deepai-accounts.rs`), installed at
`~/.local/bin/deepai-accounts` (desktop entry `Terminal=false`, custom icon:
navy tile + orange bridge, generated by `assets/generate_icon.py` →
`assets/deepai-accounts.png` installed to hicolor icon theme as
`deepai-accounts`, 256² raw RGBA embedded as the egui window icon).

- Lists accounts from DAS1 secrets: username, plan, Theos balance
  (`GET /deepai_code/theos` with `X-DeepAI-Code-Machine: sha256(/etc/machine-id)`
  → `balance`/`granted`/`refresh_at`; `GET /get_usage_summary`
  `credits_remaining` is a separate overage field, not Theos), bridge
  quota/overload state from `/health` `account_detail` (orange rows when
  marked), connect expiry. `--snapshot` prints the same columns
  (label, user, plan, bal/granted, bridge state) without a window.
- **Login new account**: vendor PKCE loopback OAuth, integrated natively —
  generates verifier/challenge + state, opens system browser at
  `https://api.deepai.org/deepai_code/desktop_auth/?state&port&code_challenge`,
  receives code on `127.0.0.1:{ephemeral}` callback, exchanges at
  `/deepai_code/desktop_auth/exchange/v2/` (fallback `/exchange/`), writes
  DAS1 secret for the next auto-named account (`a<N>`), restarts bridges.
- **Open in DeepAI Code**: launches vendor GUI with that account's home.
- **Restart bridge services**: `systemctl --user restart` for 8798/8799
  (needed after adding an account; service loads secrets at startup only).
- **Pin selected / Unpin**: writes `rust-bridge-pin.txt` in the cache dir
  (`BRIDGE_PIN_FILE` overrides); bridge tries pinned account first among
  healthy accounts. Restart applied automatically by the button.
- **Clear marks (quota/overload)**: removes the selected account's entry
  from the bridge state file, restarts bridges.
- **Re-login selected**: reruns the PKCE flow overwriting that account's
  DAS1 secret (rotate/refresh credentials).
- **Delete selected**: two-click confirm (10s window), then permanent.
  `a<N>` deletes only its own dir under the accounts dir (path-checked);
  `default` deletes only its DAS1 secret file. Also clears pin if deleted
  account was pinned. Bridges restart after.
- CLI equivalents (no auto-restart; print reminder): `--delete <label>`,
  `--clear-health <label>`, `--pin <label>`, `--unpin`.

## Known limits / watch items

- Lane: when upstream drops Theos ≤10, bump `DEEPAI_LANE` (re-capture from
  updated app if value unknown).
- New accounts: DAS1 secrets come from vendor app accounts. Fresh login
  without the app (`connect` CLI) untested.
- Premier/quota error texts pass through from upstream; classification
  word lists carried over from Python bridge.
- Bundle ToS notice states the service is for the app — direct upstream
  interaction is the user's call.
