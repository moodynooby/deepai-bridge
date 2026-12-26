# deepai-bridge

Legitimate ACP, OpenAI-compatible HTTP, and Control GUI bridges for **DeepAI Code** using its official local orchestration WebSocket (`deepai auth session issue` + `ws://127.0.0.1:3773/ws?orchestrationProtocol=2`).

No secret-file decryption, no spoofed headers. Requires `deepai` desktop or `deepai serve --no-browser` running for each active profile.

## Components

1. **`deepai-acp`** ([src/bin/deepai-acp.rs](src/bin/deepai-acp.rs), installed at `~/.local/bin/deepai-acp`)
   - Speaks **ACP v1** (JSON-RPC 2.0 over stdio).
   - Launches DeepAI Code threads (`runtimeMode: "full-access"` by default, overridable via `DEEPAI_ACP_RUNTIME_MODE`) driving the official Pi harness.
   - Forwards tool approval prompts (`runtime-request.updated`) to ACP `session/request_permission` (`allow_once`, `allow_always`, `reject_once`).
   - Wired into Hermes via the `deepai-acp` provider plugin (`~/.hermes/plugins/model-providers/deepai-acp/`).

2. **`deepai-orch-bridge`** ([src/bin/deepai-orch-bridge.rs](src/bin/deepai-orch-bridge.rs), installed at `~/.local/bin/deepai-orch-bridge`)
   - Speaks **OpenAI-compatible HTTP** on `127.0.0.1:8899` (managed by `~/.config/systemd/user/deepai-orch-bridge.service`).
   - Endpoints: `/health`, `/v1/health`, `/v1/models`, `/v1/models/{id}`, `/v1/chat/completions` (streaming SSE & non-streaming, `<tool_call>` parsing).
   - Launches orchestration threads with `runtimeMode: "full-access"` (`DEEPAI_ORCH_RUNTIME_MODE` overrides).
   - Multi-profile failover with persisted health/cooldown state (`~/.cache/deepai-transport/orch-bridge-state.json`, `ORCH_BRIDGE_STATE_FILE` overrides), per-profile concurrency guard + request queueing (`DEEPAI_QUEUE_TIMEOUT_SECONDS`, default `300`), per-(profile, model) `model_not_found` deny cache (`DEEPAI_MODEL_DENY_SECONDS`, default `3600`), `DEEPAI_FALLBACK_MODEL`, and `BRIDGE_STRICT_TOOLS=1` (`503 deepai_tool_key_unavailable`).
   - JSONL request journal (`~/.cache/deepai-transport/orch-bridge-<port>.jsonl`) with 10 MB rotation, per-profile `attempts`, `tools_offered`, `tool_outcome`, `stream_end`, and optional `BRIDGE_LOG_BODIES=1`.
   - Wired into OpenCode (`~/.config/opencode/opencode.json`) and Hermes (`~/.hermes/config.yaml` `custom_providers`).

3. **`deepai-control`** ([src/main.rs](src/main.rs), installed at `~/.local/bin/deepai-control`, desktop entry [deepai-control.desktop](deepai-control.desktop))
   - Embedded `axum` web dashboard (`http://127.0.0.1:8898/`) + CLI for managing profiles (`default` + `~/.local/share/deepai-accounts/*`).
   - Web UI actions: switch active profile (`active-account.json`), start/stop headless `deepai serve --no-browser`, launch desktop app, inspect auth sessions, clear quota/overload marks, and delete non-default profiles.
   - CLI flags: `--port <port>`, `--no-open`, `--snapshot`, `--use <label>`, `--delete <label>`, `--clear-health <label>`.

## Build & Install

```bash
cargo build --release
install -m 755 target/release/deepai-control target/release/deepai-orch-bridge target/release/deepai-acp ~/.local/bin/
systemctl --user restart deepai-orch-bridge.service
```
