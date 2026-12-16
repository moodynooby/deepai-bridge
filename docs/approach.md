# Approach: old (Python/Electron token capture) vs new (Rust direct upstream)

Both stacks expose the same local OpenAI-compatible endpoints
(`8799` plain, `8798` strict-tools) to clients (OpenCode, Hermes, scripts).
They differ in *where model calls actually go* and *what auth artifact is used*.

| | Old (Python, ≤ `5863b6d`) | New (Rust, current root) |
|---|---|---|
| Upstream | vendor app's loopback model server (random port, per app instance) | `https://api2.deepai.org/deepai_code/*` directly |
| Auth artifact | in-memory capability token (`Authorization: Bearer <hex64>`) captured from the running app | DAS1 `apiKey` (static per account) + `X-DeepAI-Code-Theos: 10` lane header |
| Vendor app process | required (spawned/managed per account) | not required for serving; only for interactive GUI / daily Theos check-in |
| Tool capability | only some captured keys are tool-capable (text-only keys 403 all tool calls) | DAS1 key works for chat + tools (verified live) |
| Failover latency | capture waits up to `DEEPAI_KEYD_WAIT=120s` per request budget | immediate (next account on reject) |
| Footprint | Electron app per active account | both bridge services ≈16 MB RSS total |
| Account health | per account+model quota/overload marks (keyd) | whole-account marks (bridge state file) |
| Login/accounts UI | curses TUI talking to keyd (8797) | egui desktop app, direct DAS1 + upstream reads |

Legacy source: git commit
`5863b6d98c6c1fe38423f7eb783b9b39a50e2802` at repo-root paths
(`keyd.py`, `transport.py`, `proxy.py`, `cdp.py`, `tui.py`, `capkey.c/.so`).
Note: that commit predates Dec-15 uncommitted tweaks, discarded during removal.
Hard-won operational lessons from the old stack: [`incidents.md`](incidents.md).

---

## The problem

The DeepAI Code desktop app (Electron) embeds a model transport: a local
OpenAI-compatible server on a random loopback port, authenticated with a
capability token that exists only in the app's memory / its harness
children's environment. Clients want a stable local endpoint
(`127.0.0.1:8798|8799/v1`) with many accounts pooled, quota/overload
failover, and tool calls. The vendor app UI is not usable as a service, so
both approaches are bridges *around* that fact — the old one by operating
the app, the new one by bypassing it after discovering the app itself only
proxies to a public API.

Shared account secret format (both stacks read it):

- Path: `~/.local/share/deepai-accounts/<label>/home/userdata/secrets/deepai-account.bin`
  (+ legacy `~/.deepai-code/...` as account `default`)
- Format: `DAS1 || nonce(12) || tag(16) || ciphertext`, AES-256-GCM,
  key `sha256("deepai-code saved secret v1")`, no AAD
- Plaintext JSON includes `apiKey` (UUID), `connect:{token,expiresAt}`,
  `username`, `isPro`. Only `username` was ever whitelisted/exposed by keyd;
  the bridge never logs keys/tokens.

---

## Old approach (Python/Electron capture)

### Components

| File | Lines | Role |
|---|---|---|
| `keyd.py` (8797) | 1888 | App lifecycle + token discovery/validation + account pool. The only token source. |
| `transport.py` (8799) | 582 | Plain OpenAI proxy: resolve `(url, token)` from keyd per request, relay to app gateway, serve model catalog. |
| `proxy.py` (8798) | 382 | Same endpoint split by capability: requests with `tools` go to a validated tool-capable keyd key or fail `503 deepai_tool_key_unavailable`; plain chat forwards to 8799. |
| `cdp.py` | 352 | Drive the app window (CDP when exposed, X11 `SendKey`/click fallback after app 0.3.60 stripped `--remote-debugging-port`); used for warmup turns, focus-guarded (`_NET_ACTIVE_WINDOW` must be the DeepAI window). |
| `capkey.c` (`.so`) | ~95 | `LD_PRELOAD` shim logging any `Authorization: Bearer …` written to a socket (`captured_keys.log`). |
| `tui.py` | 254 | Curses accounts dashboard over keyd HTTP (`a` add+launch, `l` launch, `p` pin, `r` refresh). Actions never send model turns. |

Supporting installed pieces (all removed 2026-12-16): systemd user units
for keyd/transport/proxy, `deepai-code-open` (launch via keyd so the app
carries the capkey preload; also repointed via `deepai-desktop-guard`
timer), `deepai-model-sync` (still present — see below).

### Request flow

```text
client ──► 8798 proxy.py ──(tools)──► keyd /token?wait=120 ──► app loopback gateway
       └─► 8799 transport.py ────────► keyd /token ──────────► app loopback gateway
                                          ▲
                          keyd ensures a validated token for some account:
                          spawn/reuse isolated app → capture → classify → probe
```

1. **Account pool init.** keyd scans `DEEPAI_ACCOUNTS_DIR` + registry
   `accounts.json` (order, per-account CDP ports from 9230, persisted
   usernames, `preferred` pin). Each account = isolated Electron profile
   (`DEEPAI_CODE_HOME` + `--user-data-dir`).
2. **Harness pin.** Before spawning, `_ensure_global_harness` rewrites the
   profile's `userdata/settings.json` `defaultModelSelection` to
   `{instanceId: "deepai", model: DEEPAI_GLOBAL_MODEL=deepai/gpt-6-luna}`,
   because only that harness mints a transport-wide key. Backup kept as
   `settings.json.keyd.bak`.
3. **Spawn.** `_spawn_app` under `capkey.so` preload (plus marker env
   `DEEPAI_BRIDGE_ACCOUNT=<id>`), duplicate-main guard, keyd as subreaper
   (`prctl(PR_SET_CHILD_SUBREAPER)`) so crashpad helpers don't orphan.
4. **Warmup.** `_warmup` sends a turn (`DEEPAI_WARMUP_TEXT`, default
   "Reply with one word: OK") via `cdp.py`, globally locked, ≤1 per app
   pid per 60 s, focus-asserted — this forces the harness to mint/expose
   the transport endpoint+token. A warmup reply is the app answering
   itself, never a leaked prompt to the user's focused window.
5. **Capture.** Token candidates from: capkey socket-write log
   (`DEEPAI_CAPKEY_LOG`), harness-child environment scraping, process
   memory scan, keyfiles. Listening ports of the app tree are enumerated
   and classified by probing (`_is_transport` vs text-only endpoint).
   Known trap: env scraping finds `T3_DEEPAI_TOKEN`, the *text-only*
   capability — every tool request 403s on it, so it must be rejected in
   favour of the transport token.
6. **Validate.** `_validate(url, token, model)` probes with a real request
   and classifies `ok | quota | overload | invalid`; tool-capability is
   checked separately. Validated pairs cached (`DEEPAI_TOKEN_TTL=45s`,
   scope/capability cache `DEEPAI_SCOPE_TTL=600s`, reject TTL 90 s).
7. **Serve `/token`.** `GET /token?wait&model&exclude&account&refresh`
   selects accounts (`_select_accounts`: preferred first, quota-marked
   always skipped, overload skipped while alternatives exist, capture
   circuit-breaker ≥3 fails → bench `DEEPAI_CAPTURE_BENCH=900s`,
   recently-failed demoted `DEEPAI_FAIL_BACKOFF=60s`), single-flight per
   account (`ensure()` lock; duplicate retries block to deadline).
   One global deadline per `/token` request
   (`DEEPAI_ENSURE_WAIT=45s` slice per pool account) — per-account budgets
   were an early-multiplied-timeout bug. Lifetimes: `idle_monitor`
   idle-closes spawned *and adopted* apps after `DEEPAI_IDLE_SECONDS=600`;
   hourly `_cleanup_files` rotates logs / removes stale `activate-*.js`.
8. **Relay.** transport/proxy forward with `Authorization: Bearer <token>`
   (+ client `Accept`/`Content-Type`), retry next account on
   quota/overload (marking via keyd `POST /quota|/overload`), refresh-retry
   same account once on 401/403, stream SSE through, or aggregate SSE →
   one `chat.completion` for `stream:false`. 32 MB request cap
   (gateway limit 33,554,432 B). transport logs each request to
   `requests.jsonl` (UA/session headers, system prefix, last message).
   Proxy waits are capped at `DEEPAI_KEYD_WAIT=120s` to stay under
   OpenCode auto-resume's 180 s silent-chunk abort.
9. **Catalog.** transport serves models from the app's decoded
   `userdata/deepai/pi/deepai/models.json` (real names/context windows),
   filtered by keyd's capable-model probe (`_account_capable` validates
   *every* model per key → union to `capable.json`, triggers
   `deepai-model-sync` → Hermes config), minus `gpt-6.2-astra`;
   fallback to the OpenCode config model list when the app is down.

### Quota / overload semantics (keyd)

Marks are per **account+model** (plus `*` whole-account), persisted in
`quota.json` / `overload.json`:

- Classification: overload = 503/529 or words ("overload", "heavy load",
  "at capacity", …); quota = 403/429 + quota words ("theos", "rate limit",
  "try again at", …). `_validate` returns them distinctly (key stays valid).
- `quota_mark`: bench ≥ `DEEPAI_QUOTA_MIN_SECONDS=86400`, or parsed
  reset time from the message ("try again at HH:MM") if later, else next
  local midnight. Hard-skip in selection, even for pinned account.
  Marking empty also stops the account's app (deferred while in-flight).
- `overload_mark`: graduated — first hit
  `DEEPAI_OVERLOAD_FIRST_SECONDS=43200` (12 h; legacy
  `DEEPAI_OVERLOAD_SECONDS` sets first), repeats
  `DEEPAI_OVERLOAD_REPEAT_SECONDS=21600` (6 h); strikes persisted as
  `hits`, clamped on load to `at+cap(hits)`; success clears.
- Manual ops: `POST /quota|/overload {action: mark|clear}`,
  `POST /pin`, `POST /accounts/add`, `GET /launch`, CLI
  `keyd.py add-account <id>`.

### Failure modes that shaped the design (see `incidents.md`)

- Transport token appears in caplog *late* and rarely (most lines are
  `eyJ…` JWT session tokens; hex64 transport tokens are scarce) — pool
  accounts needing 45–86 s captures kept every client retry respawning
  apps until the capture circuit breaker was added.
- One account (a5) never captured at all (explicit 150 s → 404) yet stayed
  "warm" in the pool.
- Failed captures leaked Electron + crashpad processes per account.
- App 0.3.60 stripped CDP → X11 fallback with strict focus guards.
- Scoped keys only allow their harness's models → advertising the full
  catalog made clients pick models that 403 mid-session (hence probing).

---

## Discovery of the direct path (2026-12-16)

1. Ran the vendor server headless without GUI:
   `ELECTRON_RUN_AS_NODE=1 deepai-code …/apps/server/dist/bin.mjs serve --port 3799 --no-browser`
   binds web + model transport with no window processes.
2. MITM-captured a scratch account's traffic: the app server itself calls
   `POST https://api2.deepai.org/deepai_code/chat/completions`,
   `GET /deepai_code/models`, `GET /get_usage_summary`, etc.
3. Proved minimal direct auth: `api-key: <DAS1 apiKey>` +
   `X-DeepAI-Code-Theos: 10` (lane range 1..10; missing/0/11+ →
   `426 lane_version_unsupported`; the app sends 10). Instance/Machine/
   Session-Affinity headers and the sponsored ticket are *not* required
   for tested models; fake Instance/Machine values are accepted.
4. Verified forced tool calls return `tool_calls`, streaming and
   round-trips work, and invalid models return upstream
   `400 model_not_found` (no local fiction needed).

---

## New approach (Rust, repo root)

Crate `deepai-bridge` (this repo root), two binaries. ~1930 lines of Rust
replace ~3550 lines of Python + C shim + Electron processes.

### Bridge (`src/main.rs`, 577 lines; `src/accounts.rs`, 185; `src/sse.rs`, 119)

```text
client ──► 8799 (strict off) ─┐
client ──► 8798 (strict tools)┴─► axum ──► api2.deepai.org/deepai_code/*  (DAS1 api-key + lane 10)
                                    accounts loaded once at startup from DAS1 secrets
```

- **Startup:** decrypt all DAS1 secrets (`accounts::load_all`: scan
  accounts dir + legacy `default`), load persisted health state and pin
  file. No app spawning, no capture, no per-request account discovery.
- **Catalog:** `GET /deepai_code/models` (cached 300 s, first account that
  answers; stale cache beats failure), served bare-id at
  `/v1/models` + `/models`, detail at `/v1/models/{id}`;
  `gpt-6.2-astra` filtered (upstream: not available on this endpoint).
- **Chat:** `POST /v1/chat/completions` — strip `deepai/` model prefix,
  forward body untouched otherwise, `Content-Type: application/json`.
  `stream:true` → SSE streamed through; upstream-streams-but-client-doesn't
  → aggregated (`sse.rs` merges streamed tool-call deltas by index,
  preserves usage/finish reason) to one `chat.completion`.
- **Parallel streams + failover + health state** (ported keyd semantics,
  whole-account scope): upstream allows one in-flight request per account, so
  the bridge tracks per-account slots and queues requests when all healthy
  accounts are busy (`DEEPAI_QUEUE_TIMEOUT_SECONDS`, default 300).
  round-robin start among free accounts; on quota (403/429 + quota words) mark
  `until = max(parsed reset, now + DEEPAI_QUOTA_MIN_SECONDS)`; on overload
  (503/529 + overload words — same word lists as Python) mark 12 h first /
  6 h repeat strikes; `409 session_busy` retries/waits without marking;
  persist to
  `~/.cache/deepai-transport/rust-bridge-state.json` (`BRIDGE_STATE_FILE`);
  success clears state+strikes and stamps `last_ok`; other 5xx mark
  `error` (5 min), 4xx client errors pass through unmarked. Marked
  accounts are tried only after healthy ones (unless all marked).
  **Pin:** label in `~/.cache/deepai-transport/rust-bridge-pin.txt`
  (`BRIDGE_PIN_FILE`) is tried first among healthy accounts.
- **Strict-tools (8798):** `BRIDGE_STRICT_TOOLS=1` → tools request with no
  usable accounts returns `503 deepai_tool_key_unavailable` (the old
  proxy contract). Both ports are the same binary; plain chat works on both.
- **Limits:** handler enforces 32 MB body (`context_length_exceeded` error
  shaped for client compaction); axum default extractor limit disabled —
  without that, bodies >2 MB died at the extractor before the handler.
- **Health:** `/health` + `/v1/health` → `{ok (any account ok), accounts,
  models, lane, strict_tools, pin, account_detail[]}` with per-account
  `state`, `until`, `strikes`, `last_error`, `last_ok`.

### Accounts app (`src/bin/deepai-accounts.rs`, 1050 lines, egui)

Installed at `~/.local/bin/deepai-accounts` (desktop entry, no terminal).
Replaces `tui.py` + keyd's `/accounts` view:

- **Read:** per-account username/plan from DAS1; usage from
  `GET /get_usage_summary` (note: its `credits_remaining` is an overage
  field reading 0.0 on free — *not* Theos); real balance from
  `GET /deepai_code/theos` with
  `X-DeepAI-Code-Machine: sha256(/etc/machine-id)` →
  `balance`/`granted`/`refresh_at`; bridge quota/overload/pin state from
  `/health` (orange rows when marked; detail pane shows theos lines +
  bridge line); connect expiry.
- **Create (login):** integrated vendor PKCE loopback OAuth, same flow
  the app uses (no embedded webview — vendor itself uses the system
  browser): verifier/challenge+state → browser to
  `https://api.deepai.org/deepai_code/desktop_auth/` → code on
  `127.0.0.1:<ephemeral>` callback → exchange at
  `api2…/deepai_code/desktop_auth/exchange/v2/` (fallback `/exchange/`)
  → write DAS1 for auto-named `a<N>` (0600) → restart bridges.
  Live-proven 2026-12-16 01:24 (user sign-in created account `a6`).
- **Update:** re-login selected (same PKCE flow overwrites that account's
  DAS1), pin/unpin, clear quota/overload marks (state-file edit + restart).
- **Delete:** two-click confirm (10 s window); `a<N>` removes only its own
  checked dir under the accounts dir, `default` removes only its secret
  file; clears pin if needed; bridges restart (secrets load at startup).
- **Launch:** vendor GUI under the selected account's home.
- **CLI:** `--snapshot` (same table, headless), `--delete <label>`,
  `--clear-health <label>`, `--pin <label>`, `--unpin`.
- The separate vendor *device-enroll* flow
  (`POST api.deepai.org/deepai_code/connect/enroll/`, Ed25519/X25519
  identity, poll + approval page) was found but not implemented — the
  desktop PKCE flow above is the app's own login path.

### Deployment

- `deepai-transport.service` → `~/.local/bin/deepai-bridge` on 8799
- `deepai-tool-proxy.service` → same binary, `BRIDGE_STRICT_TOOLS=1`, on 8798
- `deepai-keyd.service` → deleted (8797 closed); legacy units/scripts/state
  removed 2026-12-16 (see README cutover notes)
- Kept: `deepai-model-sync` timer — syncs Hermes' model list/context
  windows from the vendor app's own decoded `models.json` (the app still
  writes that when run); without keyd's `capable.json` it no longer
  filters to probed models.
- Vendor desktop entry now execs `/opt/DeepAI Code/deepai-code` directly.

---

## Comparison notes / trade-offs

| Aspect | Old | New | Note |
|---|---|---|---|
| Per-model marks | account+model | whole-account | One model's quota now benches the account for all models ≥24 h. Accepted simplification; keyd's `*` mark was the common case. |
| Capable-model probing | validated every model/key | none | Serves upstream catalog minus astra. Direct DAS1 keys passed premier-model tests; a scoped key would 403 mid-session (old failure mode) — now surfaced as upstream error + account failover. |
| Catalog when upstream down | app `models.json`, then OpenCode config | stale cache only, else 502 | Needs a reachable account once. |
| `/v1/responses` | forwarded to app gateway (native Responses API) | 404, not implemented | No current local client uses it (Hermes=`chat_completions`). |
| Request logging | `requests.jsonl` per request | `bridge-<port>.jsonl` JSONL (metadata, attempts, tool names, errors, stream failures; bodies opt-in via `BRIDGE_LOG_BODIES=1`) | Bodies still off by default: opt-in only, capped, `api-key` never logged. |
| Pin/preferred | keyd `/pin` + registry | pin file, first among healthy | Semantics preserved, minus registry persistence. |
| Daily Theos check-in claim | done by the app itself (machine-proof nonce flow) | unchanged — vendor GUI still required to claim; bridge only *reads* balance | Neither bridge ever implemented the claim. |
| App lifecycle mgmt | spawn/idle-close/stop-on-quota/adopt | none | GUI launches from the accounts app are unmanaged; irrelevant to serving. |
| Capture machinery | capkey/CDP/X11/env+memory scraping, ensure locks, deadlines | — | Obsolete by design once DAS1 auth was proven sufficient. |

### Deliberately not ported (obsolete under direct upstream)

CDP driving + warmup, capkey LD_PRELOAD, token scraping/discovery/
classification, text-vs-tool key validation & routing split, ensure
single-flight locks and capture deadlines/circuit-breakers, app
spawn/idle-close/adopt/crashpad cleanup, `DEEPAI_ADOPT_FOREIGN`,
sponsored-authorize ticket, keyd HTTP API (8797) and `tui.py` (replaced
by egui app), most `DEEPAI_*` capture knobs. Ported knobs:
`DEEPAI_QUOTA_MIN_SECONDS`, `DEEPAI_OVERLOAD_{FIRST,REPEAT,}_SECONDS`
(same names/defaults as keyd), `DEEPAI_ACCOUNTS_DIR`; new:
`BRIDGE_ADDR`, `BRIDGE_STRICT_TOOLS`, `BRIDGE_STATE_FILE`,
`BRIDGE_PIN_FILE`, `DEEPAI_LANE`.

## Rollback

Legacy source: `git checkout 5863b6d -- keyd.py proxy.py transport.py cdp.py tui.py capkey.c capkey.so`
(full hash in README). Units/backups were deleted — recreate user units by
hand (`keyd.py` 8797, `transport.py` 8799 symlink target, `proxy.py` 8798),
then `systemctl --user daemon-reload` and enable. The Dec-15 uncommitted
Python tweaks beyond `5863b6d` were discarded during cleanup (accepted).

---

## Reproducing the legacy Python approach (from analysis, no git needed)

Verdict: **yes, reproducible from this document** — the section below is a
build spec reconstructed from analyzing the old codebase (final Dec-15
working-tree design). The `5863b6d` checkout is only a shortcut to the
exact earlier code; note it predates the Dec-15 fixes (graduated overload,
global `/token` deadline, capture circuit breaker, fail demotion), which
are described here from analysis/incident notes but are *not* in `5863b6d`.

### Prerequisites

- Linux desktop session (X11/Wayland) — app spawn and X11 warmup fallback
  need `DISPLAY`; vendor binary at `~/Applications/DeepAI Code` or
  `/opt/DeepAI Code/deepai-code` (override `DEEPAI_APP_BIN`).
- At least one DAS1 account secret (created by logging into the vendor
  app), under `~/.local/share/deepai-accounts/<label>/home/userdata/secrets/deepai-account.bin`
  or legacy `~/.deepai-code/userdata/secrets/deepai-account.bin` (`default`).
- Python 3 stdlib + `cryptography` (keyd: AESGCM DAS1 decrypt for the
  username whitelist) + `websockets` (cdp.py sync client only).
  `tui.py` needs only curses (stdlib).

### Build the capture shim

```bash
cc -shared -fPIC -O2 -o capkey.so capkey.c -ldl
```

`capkey.c` interposes `write`/`send` (via `dlsym(RTLD_NEXT, …)`), scans
outgoing bytes for `Authorization: Bearer <token>`-shaped strings
(token charset `[A-Za-z0-9._\-~+/=:]`, ≤256 chars), dedupes consecutive
repeats, appends to `$DEEPAI_CAPKEY_LOG` (default
`~/.cache/deepai-transport/captured_keys.log`). keyd looks for `capkey.so`
**next to `keyd.py`** and sets `LD_PRELOAD` for spawned apps only if the
file exists — so build it in the repo dir before starting keyd.

### Runtime layout created by keyd

All state under `~/.cache/deepai-transport/` (`CACHE`):

| File | Content |
|---|---|
| `accounts.json` | registry `{order:[ids], cdp_ports:{id:port}, usernames:{id:name}, preferred:id\|null}` |
| `quota.json` | `{account: {model\|"*": {until, at, hits, message}}}` |
| `overload.json` | same shape as quota |
| `capable.json` | `{models:[ids…], ts}` — union of per-model probe results |
| `keyd_state.json` | last stored `{account,url,token,pid,ts}` per current() |
| `keyd.log`, `app.log`, `captured_keys.log`, `requests.jsonl` | daemon log / app launch log / capkey log / transport request log |
| `accounts/activate-*.js` | transient warmup CDP scripts (hourly cleanup >1 d) |

Registry init: read existing `accounts.json` if valid (ids match
`[a-zA-Z0-9_-]+`, excluding `default` from order), append any account dirs
found on disk, assign `default` CDP 9222 and others from 9230 upward
(reusing saved ports), restore persisted usernames, then
`_refresh_identity` overwrites each username from its DAS1 secret
(whitelist `username` only; failure keeps the persisted one), re-save.

### Environment knobs (final defaults)

```text
DEEPAI_ACCOUNTS_DIR=~/.local/share/deepai-accounts
DEEPAI_APP_BIN=                      (else ~/Applications/DeepAI Code, /opt/DeepAI Code/deepai-code)
DEEPAI_ADOPT_FOREIGN=1               (adopt already-running app instances)
DEEPAI_GLOBAL_INSTANCE=deepai
DEEPAI_GLOBAL_MODEL=deepai/gpt-6-luna
DEEPAI_IDLE_SECONDS=600              DEEPAI_TOKEN_TTL=45 (token cache)
DEEPAI_SCOPE_TTL=600                 (capability probe cache)
DEEPAI_ENSURE_WAIT=45                (per-account slice of one /token budget)
DEEPAI_FAIL_BACKOFF=60               (recently-failed demotion window)
DEEPAI_CAPTURE_BENCH=900             (cap_fails>=3 bench)
DEEPAI_REJECT_TTL=90                 (rejected token/endpoint pair TTL)
DEEPAI_QUOTA_MIN_SECONDS=86400
DEEPAI_OVERLOAD_FIRST_SECONDS=43200  (DEEPAI_OVERLOAD_SECONDS sets first; older single-knob=86400)
DEEPAI_OVERLOAD_REPEAT_SECONDS=21600
DEEPAI_KEYD_WAIT=120                 (proxy.py client wait; < OpenCode 180s abort)
DEEPAI_KEYD_URL=http://127.0.0.1:8797 (tui.py)
DEEPAI_WARMUP=1  DEEPAI_WARMUP_TEXT="Reply with one word: OK"
DEEPAI_CDP_PORT=9222                 (default acct; others assigned 9230+)
DEEPAI_CAPKEY_LOG=~/.cache/deepai-transport/captured_keys.log
```

Scraped harness-env names (capture candidates, *not* trusted alone):
`T3_DEEPAI_MODEL_TOKEN` (`DEEPAI_OPENCODE_TOKEN`), `T3_DEEPAI_QUERY_TOKEN`
(`DEEPAI_MODEL_TOKEN_SHELL`), `DEEPAI_TOKEN`. Set by keyd into spawned
app env: `DEEPAI_CODE_HOME=<acct home>`, `DEEPAI_BRIDGE_ACCOUNT=<id>`,
`DEEPAI_CAPKEY_LOG`, `DEEPAI_CDP_PORT`, `LD_PRELOAD=<repo>/capkey.so`,
plus forwarded `DEEPAI_SEND_POS`, `DEEPAI_WINDOW_PID` for the X11 path.

### Units (reconstructed — originals deleted)

```ini
# deepai-keyd.service
[Service]
ExecStart=/usr/bin/python3 $HOME/Projects/deepai-bridge/keyd.py
Environment=DISPLAY=:0
Environment=WAYLAND_DISPLAY=
Environment=ELECTRON_OZONE_PLATFORM_HINT=x11
Environment=PYTHONUNBUFFERED=1
KillMode=process            # load-bearing: cgroup kill SIGTERMs Electron helpers
[Install]
WantedBy=default.target

# deepai-transport.service   (symlink: ~/.local/bin/deepai-transport -> <repo>/transport.py)
[Service]
ExecStart=$HOME/.local/bin/deepai-transport

# deepai-tool-proxy.service
[Service]
ExecStart=/usr/bin/python3 $HOME/Projects/deepai-bridge/proxy.py
```

Helper scripts (verbatim reconstructions):

```sh
# deepai-code-open — launch via keyd so the app carries the capkey preload
#!/bin/sh
if curl -sf -m 60 http://127.0.0.1:8797/launch >/dev/null; then
    exit 0
fi
exec "/opt/DeepAI Code/deepai-code" "$@"
```

```sh
# deepai-desktop-guard — timer kept the vendor shortcut pointed at the above,
# because the app updater rewrites org.deepai.code.desktop itself
#!/bin/sh
entry="$HOME/.local/share/applications/org.deepai.code.desktop"
want='Exec=/home/manasd/.local/bin/deepai-code-open %U'
[ -f "$entry" ] || exit 0
cur=$(grep -m1 '^Exec=' "$entry" || true)
[ "$cur" = "$want" ] && exit 0
sed -i "s#^Exec=.*#$want#" "$entry"
```

### Algorithms (reimplementation spec)

**Selection** (`_select_accounts(model, exclude, explicit)`): explicit →
only that account (unknown → 404). Else registry order with `preferred`
moved to front; drop excluded/missing; **quota-active (model or `*`)
always skipped**; then (non-explicit) drop accounts with
`cap_fails>=3` inside `CAPTURE_BENCH` (empty result is intentional — fast
404); skip overloaded only if a non-overloaded survivor remains; sort
accounts failed within `FAIL_BACKOFF` last (by `fail_ts` age).

**Ensure** (single-flight per account): cached token younger than
`TOKEN_TTL` (and model-capable) returns immediately. Otherwise take the
account lock (concurrent callers block to deadline), spawn if no app
(process-tree scan by profile marker; adopt foreign instance if
`DEEPAI_ADOPT_FOREIGN`), pin harness in `settings.json`, warm up
(global warmup lock, ≤1/pid/60 s; CDP `eval`/`send` text if
`--remote-debugging-port` alive, else X11: pick largest window of app
pid, assert `_NET_ACTIVE_WINDOW` is that DeepAI window — EWMH, KWin-by-pid
fallback — refuse to type otherwise; then click input + type/send).
Discover until deadline: gather candidates (capkey-log tokens, harness
env tokens, `/proc/<pid>/mem` token scan bounded by deadline, token
keyfiles), enumerate listening ports of the app tree, classify each
endpoint by probe response (`_is_transport` true only for the real
model gateway; text-only endpoint classified separately and rejected
for tool use), match best (endpoint, token) pair, `_validate` it.
On store: reset `cap_fails`, stamp `last_used`. On failure: `cap_fails++`,
`fail_ts=now`. Background `_scan_worker` gated on the same lock;
`_store`/`current()` maintain the token cache; rejected pairs remembered
`REJECT_TTL` seconds.

**`/token?wait=N&model=&exclude=a,b&account=&refresh=1`**: one global
deadline = now+wait (default slice `ENSURE_WAIT` per candidate when
pooling/explicit-or-single account gets the full budget); try candidates
from selection in order, refresh forces re-ensure; success →
`{url, token, account, …}`; exhaustion → 404 `{error}` (distinct messages
for all-excluded / model-filtered / no-candidate).

**Classify** (`_classify(status, text)` / proxy equivalents): overload if
status ∈ {503,529} or text (lowercased) contains any overload word
(`overload, heavy load, at capacity, no capacity, capacity exceeded,
servers are busy, server is busy, high demand, temporarily unavailable,
try again later`); quota if 403/429 and text contains any quota word
(`theos, rate limit, too many requests, daily limit, quota,
try again at`). `_validate` distinguishes `ok|quota|overload|invalid`
— quota/overload do *not* invalidate the key.

**Marks**: `quota_mark` until = max(now+`QUOTA_MIN_SECONDS`,
`_quota_reset(msg)`) where reset parses `try again at|resets at|reset at|
available at|until HH:MM[:SS] am/pm` → next local occurrence +5 s, else
next local midnight +60 s; empty-account marks use key `*` and also stop
the app. `overload_mark` hits+1 → cooldown first (`…FIRST…`) / repeat
(`…REPEAT…`) seconds, key `*` in committed code (per-model keys supported
by the store/view), entry `{until: now+cooldown, at: now, hits, message}`.
Load-time clamp: pre-existing marks capped to `at + cap(hits)`.
Clear removes entries (model-scoped or `*`) and clears matching
`last_error="overloaded:…"` state. `_stop_account_app`: SIGTERM whole
tree (roots + descendants + crashpad pids), wait, SIGKILL; clears state
only when verified dead; stops deferred while a request is in-flight,
completed by `idle_monitor` (also idle-closes untouched apps after
`IDLE_SECONDS` unless busy: >2 CPU ticks/s over 60 s sample window).

**Catalog**: per-account ids from
`<home>/userdata/deepai/pi/deepai/models.json`
(`providers.deepai.models[]`, `default` also tries
`~/Applications/DeepAI Code.home/.deepai-code`), minus `gpt-6.2-astra`.
`_account_capable` probes every id with the current token
(ok/quota/overloaded = capable), cached `SCOPE_TTL` per token;
`capable_models()` unions accounts → `capable.json` → on change spawns
`deepai-model-sync` (still installed; reads app `models.json` + filters
Hermes block). transport `_caps()` = keyd `/models` (60 s cache, ignored
when `source=="no key"` or empty); `_config_models()` = OpenCode
`providers.deepai.models` fallback with `context_window` default 128000.

**Endpoints** (keyd 8797): `GET /health→{ok,app_pid,idle}`,
`GET /accounts→{accounts:[{id,state:empty|overload|ready|running|stopped,
pid,quota,overload,quota_hits,overload_hits,last_used,err,…}],preferred}`,
`GET /token?…`, `GET /launch?account=→{ok,account,pid}`,
`GET /models→{models,source:probed|no key}`,
`POST /quota|/overload {account,model,action:mark|clear,message}`,
`POST /pin {account}` (`""` unpins), `POST /accounts/add {account,launch}`,
CLI `keyd.py add-account <id>`. transport (8799) / proxy (8798):
`GET /v1/models|/models`, `/health|/v1/health`, `POST /v1/chat/completions`
and transport-only `/v1/responses` (path forwarded verbatim to the app
gateway); proxy forwards any path: tools→keyd tool key, else→8799 relay.

**Runbook**: build shim → write units → `daemon-reload`,
`enable --now deepai-keyd.service` → `curl 127.0.0.1:8797/health` →
`curl 127.0.0.1:8797/token?wait=120` (first call spawns app + warmup;
expect up to ~2 min) → `curl 127.0.0.1:8799/v1/models` → one tiny chat
completion through 8799 and one forced-tool call through 8798 →
`python3 tui.py` sanity view. Known-variable parts: exact original unit
`[Unit]`/`[Install]` extras beyond those shown, and the already-dead
`deepai-token-watcher` (`watcher.py`, memory-scan only, nothing reads its
output — do not resurrect).

Caveat on fidelity: behaviors marked Dec-15 above (graduated overload,
global deadline, capture breaker, fail demotion, stop-app hardening)
come from incident analysis of the final working tree; `5863b6d` code
has the earlier simpler forms (single 86400 s overload knob, per-account
wait budgets — the bug those fixes addressed). Everything else —
capture sources order, focus-guarded warmup, harness pin, catalog
probing, mark shapes — is as analyzed from the `5863b6d` sources.
