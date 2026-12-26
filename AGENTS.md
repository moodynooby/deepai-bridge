# Agent Instructions

## Project Scope

The active implementation is the Bun/TypeScript project under `src/`, which provides ACP v1, OpenAI-compatible HTTP, Anthropic Messages, and the control dashboard. It connects to DeepAI Code's official local orchestration WebSocket at `ws://127.0.0.1:3773/ws?orchestrationProtocol=2`.

This is local developer tooling. Use the official local service; do not decrypt secret files or spoof service headers. Keep listeners bound to loopback unless a change explicitly requires otherwise. The `deepai` desktop app or `deepai serve --no-browser` must be running for each active profile.

## Development

- From the repository root, use `bun test` for tests, `bun run build` for standalone binaries, and `bun run start`, `bun run acp`, or `bun run control` to run the services.
- `bun run typecheck` runs the TypeScript check.
- Prefer Bun for TypeScript scripts, tests, type checks, builds, and package installation. Prefer built-in Bun and platform APIs and follow the project's existing patterns.
- Keep `bun.lock` in sync when changing dependencies. Do not commit generated `target/`, `node_modules/`, or `dist/` output.
- Do not add a dependency or framework when an existing runtime API or project helper covers the need.

## Deployment Context

Changing source does not update installed programs or services. Verify the active deployment before installing, restarting, or claiming a change is live.

- Installed command names: `~/.local/bin/deepai-acp`, `~/.local/bin/deepai-orch-bridge`, and `~/.local/bin/deepai-control`.
- The HTTP bridge service is `~/.config/systemd/user/deepai-orch-bridge.service`, normally bound to `127.0.0.1:8899`; the control dashboard normally uses `127.0.0.1:8898`.
- Health/cooldown state defaults to `~/.cache/deepai-transport/orch-bridge-state.json` (`ORCH_BRIDGE_STATE_FILE` overrides it). Request journals are rotated JSONL files in the same cache directory.
- Profiles live in `~/.local/share/deepai-accounts/`; the default profile is managed separately.

## References

- [README.md](README.md) describes the active TypeScript implementation and its build.
