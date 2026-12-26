import { spawn } from "node:child_process";
import { loadConfig } from "../core/config.ts";
import { HealthStore } from "../core/health.ts";
import {
  deleteProfile,
  discoverProfiles,
  pinActiveProfile,
  readActiveProfile,
  tcpAlive,
  unpinActiveProfile,
} from "../core/profiles.ts";

const cfg = loadConfig();
const args = process.argv.slice(2);
const bridgeBase = `http://${cfg.bindHost}:${cfg.bindPort}`;

function flagVal(name: string): string | null {
  const idx = args.indexOf(name);
  return idx >= 0 && args[idx + 1] ? args[idx + 1]! : null;
}

function openBrowser(url: string): void {
  const child = spawn("xdg-open", [url], { detached: true, stdio: "ignore" });
  child.unref();
}

async function printSnapshot(): Promise<void> {
  let health: Record<string, unknown> | null = null;
  try {
    const res = await fetch(`${bridgeBase}/health`, { signal: AbortSignal.timeout(3_000) });
    health = (await res.json()) as Record<string, unknown>;
  } catch {
    // bridge not running
  }
  const active = readActiveProfile(cfg)?.label ?? "auto";
  const profiles = discoverProfiles(cfg);
  const ok = Boolean(health?.ok);
  const ws = Boolean(health?.ws_connected);
  const modelsCount = Number(health?.models_count ?? 0);
  console.log(
    `bridge: ${ok ? "ok" : "down"} | ws: ${ws ? "connected" : "disconnected"} | models: ${modelsCount} | active: ${active}`,
  );
  console.log(
    `${"PROFILE".padEnd(12)} ${"PORT".padEnd(6)} ${"LIVE".padEnd(6)} ${"USER".padEnd(20)} ${"BALANCE".padEnd(18)} ${"MARK".padEnd(14)}`,
  );
  const healthProfiles = Array.isArray(health?.profiles)
    ? (health!.profiles as Array<Record<string, unknown>>)
    : [];

  for (const p of profiles) {
    const live = await tcpAlive(p.port);
    const hp = healthProfiles.find((x) => x.label === p.label);
    const acct = (hp?.account as { status?: { username?: string; allowance?: { balance?: string; granted?: string } } } | undefined)?.status;
    const labelDisp = active === p.label ? `${p.label}*` : p.label;
    const user = acct?.username || "-";
    const bal = acct?.allowance ? `${acct.allowance.balance ?? "0"}/${acct.allowance.granted ?? "0"}` : "-";
    const mark = typeof hp?.health_state === "string" && hp.health_state ? hp.health_state : "-";
    console.log(
      `${labelDisp.padEnd(12)} ${String(p.port).padEnd(6)} ${(live ? "yes" : "no").padEnd(6)} ${user.padEnd(20)} ${bal.padEnd(18)} ${mark.padEnd(14)}`,
    );
  }
}

async function main(): Promise<void> {
  if (args.includes("--help") || args.includes("-h")) {
    console.log(
      "Usage: deepai-control [--no-open] [--snapshot | --use <label> | --unpin | --delete <label> | --clear-health <label>]",
    );
    return;
  }
  if (args.includes("--snapshot")) {
    await printSnapshot();
    return;
  }
  if (args.includes("--unpin")) {
    const existed = unpinActiveProfile(cfg);
    // Notify running unified bridge if live (no restart needed).
    await fetch(`${bridgeBase}/api/profiles/unpin`, { method: "POST" }).catch(() => {});
    console.log(
      existed
        ? "Unpinned profile — auto failover order active"
        : "No profile was pinned (already auto order)",
    );
    return;
  }
  const useLabel = flagVal("--use");
  if (useLabel) {
    const prof = discoverProfiles(cfg).find((p) => p.label === useLabel);
    if (!prof) {
      console.error(`Unknown profile '${useLabel}'`);
      process.exit(1);
    }
    pinActiveProfile(cfg, prof);
    await fetch(`${bridgeBase}/api/profiles/${encodeURIComponent(useLabel)}/activate`, {
      method: "POST",
    }).catch(() => {});
    console.log(`Switched active profile to '${prof.label}' (port ${prof.port})`);
    return;
  }
  const delLabel = flagVal("--delete");
  if (delLabel) {
    const prof = discoverProfiles(cfg).find((p) => p.label === delLabel);
    if (!prof) {
      console.error(`Unknown profile '${delLabel}'`);
      process.exit(1);
    }
    await deleteProfile(cfg, prof);
    console.log(`Deleted profile '${prof.label}'`);
    return;
  }
  const clearLabel = flagVal("--clear-health");
  if (clearLabel) {
    const store = new HealthStore(cfg);
    const cleared = store.clearMark(clearLabel);
    await fetch(`${bridgeBase}/api/profiles/${encodeURIComponent(clearLabel)}/clear-marks`, {
      method: "POST",
    }).catch(() => {});
    console.log(cleared ? `Cleared marks for '${clearLabel}'` : `'${clearLabel}' has no marks`);
    return;
  }

  // Default: open unified dashboard served directly by deepai-bridge
  const url = `${bridgeBase}/`;
  console.log(`DeepAI Code Control dashboard: ${url}`);
  if (!args.includes("--no-open")) {
    openBrowser(url);
  }
}

void main();
