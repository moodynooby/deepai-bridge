# Incidents and hard-won rules

History that explains why the code looks the way it does. Current design is in
`README.md`; this file is the "why".

## 2026-12-10/11 — crash loop: two owners of one Electron app

keyd must own the app because `ptrace_scope=1` only allows reading descendants.
The desktop session also restored the app, so keyd treated the session instance
as foreign, SIGTERMed it, spawned its own, lost the Electron singleton lock,
exited, retried — 128 spawns in 15 minutes, 145 zombies.

Three bugs made it worse:

| Bug | Fix |
| --- | --- |
| Subreaper never reaped children | `reap()` runs `waitpid(WNOHANG)` in the supervise loop, skipping the `Popen` child so its exit code survives |
| `app_running_pids()` matched `"deepai-code"` anywhere in the cmdline, killing unrelated shells and agent helpers | match `/proc/<pid>/exe` basename, exclude `--type=`, crashpad, `app.asar/node_modules`, and `.js/.mjs/.cjs` script processes |
| fixed 3 s respawn, stderr to `/dev/null` | 60 s backoff after a short-lived exit, reset after a stable minute; stderr → `app.log`, rotated at 2 MB, exit logged as `app exited rc=… after …s` |

Current behaviour: a user-started app is **adopted**, and restarted only when it
has no turn in flight; shortcuts go through `deepai-code-open` → `/launch` so
new instances are always keyd's.

## 2026-12-11 15:44 — X cookie rotation

XWayland restarted and rotated its cookie to `/run/user/1000/xauth_*`. keyd had
`DISPLAY=:0` and no `XAUTHORITY`, so every spawn died with `Missing X server or
$DISPLAY` / `Authorization required, but no authorization protocol specified`
and the respawn loop returned. keyd now falls back to the newest
`/run/user/<uid>/xauth_*` when `XAUTHORITY` is unset or points at nothing.

## 2026-12-11 — "GPU process isn't usable. Goodbye."

`exitCode: 15` plus `Failed to send GetTerminationStatus message to zygote` was
misread as broken graphics. The GPU is fine (Intel UHD 620,
`/dev/dri/renderD128`, `direct rendering: Yes`). The app was being SIGTERMed —
by `pkill -x deepai-code`, by a cgroup kill on `deepai-keyd.service`, or by the
ownership fight above — and Electron turns a killed GPU process into a fatal
error.

Rules that came out of it:

- `KillMode=process` on `deepai-keyd.service`, so a daemon restart never reaches
  the app tree.
- Never `pkill -x deepai-code` or `pkill -f deepai-code` (`-f` also matches the
  invoking shell). Kill `keyd.app_running_pids()`.
- Never pass `--disable-gpu`; it was a wrong fix and was reverted everywhere.

## 2026-12-11 — 403 `This harness cannot access this operation.`

The bridge was reading a text-only token (`T3_DEEPAI_TOKEN`, later
`tool_latest.json`) and sending it with `tools`. The model server answers such a
key with that 403; only a key captured from the `Authorization` header of a real
agent turn carries tools. Hermes also pointed at `8799` while the tool-capable
upgrade lived in `8798`.

Payload shape matters too: a request carrying `tools` needs a `system` message,
otherwise the server returns 400 `This request cannot be accepted.` before it
even looks at the key (`keyd._validate` mirrors the accepted shape).

End state: the text-only sources (`state.json`, `tool_latest.json`, env
scraping, the proxy's fallback to the plain bridge) were deleted on 2026-12-15.
Both `8798` and `8799` resolve from keyd; a `tools` request without a
tool-capable key returns `503 deepai_tool_key_unavailable` instead of silently
degrading.

## 2026-12-15 — 403 `This model requires its assigned harness.`

Not plan gating, not the server. The app mints the key from the instance it
boots under (`settings.json → defaultModelSelection.instanceId`):
`deepai-deepseek` scopes it to deepseek ids, `deepai` (managed-pi) covers the
whole catalog. keyd now pins `deepai` before every spawn, and `capable.json` is
cached per token so a new key re-probes. One key answers deepseek, cyber,
claude, kimi and minimax concurrently; 31/31 catalog models probe 200. See
`README.md`.

## 2026-12-16 — 400 `Model '…' is not available on this endpoint.`

Not a dead key and not a bridge bug: upstream model entitlement is **per
account**. One account answers 200 for `deepseek-v4.1-flash-1214` while another
answers 400 `model_not_found` for the same id in the same minute. The bridge
first treated that 400 as passthrough, so whichever account round-robin picked
decided whether the turn worked — the same model "randomly" failed.

Fix: classify it as `model_missing`, fail over to the next account, and skip
that (account, model) pair for `DEEPAI_MODEL_DENY_SECONDS` (default 1 h,
in-memory). Never a health mark: the account still serves models it owns. If
every account says the model is missing, the last 400 is returned unchanged, so
a genuinely bad model id still surfaces as such.

If *every* account lacks the model, the request is retried once against
`DEEPAI_FALLBACK_MODEL` (default `deepseek-v4.1-flash`, a cheaper DeepSeek) so
the client still gets a completion instead of a 400; the log line carries
`fallback_model`. The fallback pass ignores the requested model's deny marks
(they are keyed per model) and is not repeated if it also fails.

## Diagnostic order when it breaks

```bash
curl -s http://127.0.0.1:8797/health          # app alive, owned by keyd?
tail -20 ~/.cache/deepai-transport/keyd.log   # spawn/adopt/capture churn
tail -40 ~/.cache/deepai-transport/app.log    # why the app exited
ps -eo stat | awk '$1 ~ /Z/' | wc -l          # zombie count, expect 0
curl -s 'http://127.0.0.1:8797/token?wait=30&model=deepai-cyber'
hermes -z 'Reply with exactly one word: OK' -m deepai-cyber --provider deepai
```

Read the 403 text before touching anything — the four messages mean four
different things (table in `README.md`).
