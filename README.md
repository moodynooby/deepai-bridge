# deepai-bridge

Local ACP v1, OpenAI-compatible HTTP, Anthropic Messages, and control dashboard services for DeepAI Code. The bridge uses DeepAI Code's official local orchestration WebSocket at `ws://127.0.0.1:3773/ws?orchestrationProtocol=2`.

This is local developer tooling. It requires the `deepai` desktop app or `deepai serve --no-browser` to be running for each active profile. Listeners default to loopback.

Each profile's backend runs in a private user+mount namespace with its own stable `<baseDir>/.machine-id` bind-mounted over `/etc/machine-id`, so DeepAI Code derives a distinct machine hash per account without modifying the host `/etc/machine-id` (user-authorized override of the earlier no-spoof rule; see `notes/machine-id-isolation.md`).

## Development

Requires Bun. Install dependencies and run the available scripts from the repository root:

```sh
bun install
bun run start
bun run acp
bun run control
bun test
bun run typecheck
bun run build
```

`bun run build` creates standalone binaries in `dist/`.

## Services

- `deepai-bridge` provides `/v1/chat/completions`, `/v1/responses`, `/v1/messages`, health/model endpoints, and the control dashboard/API.
- `deepai-acp` speaks ACP v1 over stdio.
- `deepai-control` provides CLI profile management and status.

The shared core handles orchestration WebSocket v2 connections, profile failover, health/cooldown tracking, model aliases, concurrency, and rotating JSONL journals. The HTTP bridge supports streaming and non-streaming chat completions, Responses API, Anthropic Messages, attachments, tool calls, CORS, and optional API-key authentication. The control dashboard supports live configuration updates and profile/session management.

The TypeScript implementation is under `src/`.
