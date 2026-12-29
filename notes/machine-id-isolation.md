# Per-account machine-ID isolation

Audience: bridge maintainers. Status: implemented 2026-12-29 by explicit user override of the bridge's no-spoof rule.

## What DeepAI Code does

`app.asar` (`src/deepai/machineId.ts` bundled): on Linux it reads `/etc/machine-id`, then `/var/lib/dbus/machine-id`, validates `[0-9a-f]{32}` (rejecting all-zero), SHA-256 hashes it, and caches the digest **once per backend process**. The digest is sent as `X-DeepAI-Code-Machine` on check-in and metered model calls, and is folded into `deepAICheckInProofRequest({ nonce, apiKey, machine })`. There is no environment-variable override.

## How the bridge isolates it

- `src/core/profiles.ts`: `ensureProfileMachineId()` creates a stable random 32-hex `<profile.baseDir>/.machine-id` (mode 0600) per profile and replaces invalid/all-zero files.
- `isolatedMachineCommand()` launches each profile's backend inside a private user+mount namespace with that file bind-mounted over `/etc/machine-id`; the host `/etc/machine-id` is never touched and no app binary or wire header is modified.
  - Primary: `bwrap --unshare-user --bind / / --bind <file> /etc/machine-id --dev-bind /dev /dev --proc /proc <bin> ...` (keeps real uid).
  - Fallback: `unshare -Urm sh -c 'mount --bind "$1" /etc/machine-id && shift && exec "$@"' ...`.
  - Desktop GUI launches add `--no-sandbox` inside the namespace (Electron's setuid helper in `/opt/DeepAI Code/chrome-sandbox` is not 4755 on this host).
- `launchHeadless()` and `launchDesktop()` both use the wrapper. `stopHeadless()` still matches by `--base-dir` in child argv.
- `GET /api/state` profile entries include `machine_id_hash` (SHA-256 of the profile's `.machine-id`) for verification.

## Verification

`bun run typecheck && bun test` — `test/core.test.ts` covers stability/uniqueness, hash, and namespace isolation (`/bin/cat /etc/machine-id` under the wrapper returns the profile ID while host ID stays unchanged).

Implementation record: [per-account isolation run](../runs/2026/d2ee4ddd-a655-47dc-9797-b5969e91f007.json).

## Limits

- One machine hash per backend process: profiles sharing one port/process share one identity.
- Prior art (`notes/theos-bypass-documentation.md`, run `6becfde3`): rotating machine ID clears `machine_bound` (per-machine free-tier quota binding) but **not** account-level `theos_exhausted`; cloud may also correlate account/network (`network_bound`).
