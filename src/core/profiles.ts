import { execFile, spawn } from "node:child_process";
import { createHash, randomBytes } from "node:crypto";
import fs from "node:fs";
import net from "node:net";
import path from "node:path";
import { promisify } from "node:util";
import type { RuntimeConfig } from "./config.ts";

const execFileAsync = promisify(execFile);

const MACHINE_ID_FILE = ".machine-id";
const MACHINE_ID_RE = /^[0-9a-f]{32}$/;

export interface Profile {
  label: string;
  baseDir: string;
  port: number;
  wsUrl: string;
}

export interface ActiveProfile {
  label: string;
  base_dir: string;
  port: number;
}

export function readProfilePort(dir: string): number | null {
  try {
    const raw = fs.readFileSync(path.join(dir, ".orch-port"), "utf8").trim();
    const n = Number.parseInt(raw, 10);
    return Number.isFinite(n) && n > 0 && n < 65536 ? n : null;
  } catch {
    return null;
  }
}

export function readActiveProfile(cfg: RuntimeConfig): ActiveProfile | null {
  try {
    const raw = fs.readFileSync(cfg.activeFile, "utf8");
    const parsed = JSON.parse(raw) as Partial<ActiveProfile>;
    if (parsed && typeof parsed.label === "string" && parsed.label.trim()) {
      return {
        label: parsed.label.trim(),
        base_dir: typeof parsed.base_dir === "string" ? parsed.base_dir : cfg.defaultBaseDir,
        port: typeof parsed.port === "number" ? parsed.port : 3773,
      };
    }
  } catch {
    // ignore missing/corrupt active-account.json
  }
  return null;
}

export function discoverProfiles(cfg: RuntimeConfig): Profile[] {
  const envBase = (process.env.DEEPAI_BASE_DIR || "").trim();
  const envWs = (process.env.DEEPAI_WS_URL || "").trim();
  if (envBase && envWs) {
    let port = 3773;
    try {
      port = Number.parseInt(new URL(envWs).port || "3773", 10);
    } catch {
      // keep default
    }
    return [{ label: "env", baseDir: envBase, port, wsUrl: envWs }];
  }

  const profiles: Profile[] = [
    {
      label: "default",
      baseDir: cfg.defaultBaseDir,
      port: 3773,
      wsUrl: "ws://127.0.0.1:3773/ws?orchestrationProtocol=2",
    },
  ];

  let nextPort = 3774;
  if (fs.existsSync(cfg.accountsDir)) {
    const entries = fs
      .readdirSync(cfg.accountsDir, { withFileTypes: true })
      .filter((d) => d.isDirectory())
      .map((d) => d.name)
      .sort();

    for (const label of entries) {
      const dir = path.join(cfg.accountsDir, label);
      const port = readProfilePort(dir) ?? nextPort;
      if (port >= nextPort) nextPort = port + 1;
      profiles.push({
        label,
        baseDir: dir,
        port,
        wsUrl: `ws://127.0.0.1:${port}/ws?orchestrationProtocol=2`,
      });
    }
  }

  const active = readActiveProfile(cfg);
  if (active) {
    profiles.sort((a, b) => (a.label === active.label ? -1 : b.label === active.label ? 1 : 0));
  }

  return profiles;
}

export function pinActiveProfile(cfg: RuntimeConfig, profile: Profile): void {
  fs.mkdirSync(path.dirname(cfg.activeFile), { recursive: true });
  const payload: ActiveProfile = {
    label: profile.label,
    base_dir: profile.baseDir,
    port: profile.port,
  };
  fs.writeFileSync(cfg.activeFile, JSON.stringify(payload, null, 2));
}

export function unpinActiveProfile(cfg: RuntimeConfig): boolean {
  if (!fs.existsSync(cfg.activeFile)) return false;
  fs.unlinkSync(cfg.activeFile);
  return true;
}

export function createProfile(cfg: RuntimeConfig, rawName: string): Profile {
  const name = rawName.trim().replace(/[^A-Za-z0-9_-]/g, "");
  if (!name || name === "default") {
    throw new Error("Enter a valid profile name (not 'default').");
  }
  const existing = discoverProfiles(cfg);
  const port = Math.max(3773, ...existing.map((p) => p.port)) + 1;
  const dir = path.join(cfg.accountsDir, name);
  fs.mkdirSync(dir, { recursive: true });
  fs.writeFileSync(path.join(dir, ".orch-port"), String(port));
  return {
    label: name,
    baseDir: dir,
    port,
    wsUrl: `ws://127.0.0.1:${port}/ws?orchestrationProtocol=2`,
  };
}

/** Stable per-profile Linux machine id, isolated via a per-process mount namespace. */
export function profileMachineIdFile(profile: Profile): string {
  return path.join(profile.baseDir, MACHINE_ID_FILE);
}

function readValidMachineId(file: string): string | null {
  try {
    const id = fs.readFileSync(file, "utf8").trim().toLowerCase();
    return MACHINE_ID_RE.test(id) && !/^0+$/.test(id) ? id : null;
  } catch {
    return null;
  }
}

export function ensureProfileMachineId(profile: Profile): string {
  fs.mkdirSync(profile.baseDir, { recursive: true });
  const file = profileMachineIdFile(profile);
  const existing = readValidMachineId(file);
  if (existing) return existing;
  const id = randomBytes(16).toString("hex");
  fs.writeFileSync(file, `${id}\n`, { mode: 0o600 });
  try {
    fs.chmodSync(file, 0o600);
  } catch {
    // best effort on existing files
  }
  return id;
}

/** SHA-256 digest of the profile's machine id — the value DeepAI Code sends as X-DeepAI-Code-Machine. */
export function profileMachineIdHash(baseDir: string): string {
  const id = readValidMachineId(path.join(baseDir, MACHINE_ID_FILE));
  return id ? createHash("sha256").update(id).digest("hex") : "";
}

export interface IsolatedCommand {
  command: string;
  args: string[];
}

/**
 * Build a command whose child sees `machineIdFile` as /etc/machine-id without changing
 * the host file. DeepAI Code hashes /etc/machine-id once per backend process and uses
 * that digest for X-DeepAI-Code-Machine and the check-in proof.
 */
export function isolatedMachineCommand(
  bin: string,
  binArgs: string[],
  machineIdFile: string,
  opts: { desktop?: boolean } = {},
): IsolatedCommand {
  const desktopArgs = opts.desktop ? ["--no-sandbox"] : [];
  const hasBwrap = fs.existsSync("/usr/bin/bwrap") || fs.existsSync("/bin/bwrap");
  if (hasBwrap) {
    return {
      command: "bwrap",
      args: [
        "--unshare-user",
        "--bind", "/", "/",
        "--bind", machineIdFile, "/etc/machine-id",
        "--dev-bind", "/dev", "/dev",
        "--proc", "/proc",
        bin,
        ...desktopArgs,
        ...binArgs,
      ],
    };
  }
  return {
    command: "unshare",
    args: [
      "-Urm", "sh", "-c",
      'mount --bind "$1" /etc/machine-id && shift && exec "$@"',
      "deepai-machine",
      machineIdFile,
      bin,
      ...desktopArgs,
      ...binArgs,
    ],
  };
}

export async function tcpAlive(port: number, host = "127.0.0.1", timeoutMs = 150): Promise<boolean> {
  return await new Promise<boolean>((resolve) => {
    const socket = net.createConnection({ host, port });
    const done = (ok: boolean) => {
      socket.removeAllListeners();
      socket.destroy();
      resolve(ok);
    };
    socket.setTimeout(timeoutMs);
    socket.once("connect", () => done(true));
    socket.once("timeout", () => done(false));
    socket.once("error", () => done(false));
  });
}

export async function wsPortReachable(wsUrl: string, timeoutMs = 150): Promise<boolean> {
  try {
    const u = new URL(wsUrl);
    const port = Number.parseInt(u.port || (u.protocol === "wss:" ? "443" : "80"), 10);
    return await tcpAlive(port, u.hostname, timeoutMs);
  } catch {
    return true;
  }
}

export function launchHeadless(cfg: RuntimeConfig, profile: Profile): void {
  fs.mkdirSync(profile.baseDir, { recursive: true });
  fs.writeFileSync(path.join(profile.baseDir, ".orch-port"), String(profile.port));
  const machineIdFile = profileMachineIdFile(profile);
  ensureProfileMachineId(profile);
  const isolated = isolatedMachineCommand(
    cfg.deepaiBin,
    ["serve", "--no-browser", "--base-dir", profile.baseDir, "--port", String(profile.port)],
    machineIdFile,
  );
  const child = spawn(isolated.command, isolated.args, { detached: true, stdio: "ignore" });
  child.unref();
}

export async function stopHeadless(profile: Profile): Promise<boolean> {
  let stopped = false;
  if (profile.label === "default") {
    try {
      await execFileAsync("systemctl", ["--user", "stop", "deepai-headless.service"]);
      stopped = true;
    } catch {
      // unit may not exist
    }
  }
  try {
    await execFileAsync("pkill", ["-f", "--", `--base-dir ${profile.baseDir}`]);
    stopped = true;
  } catch {
    // no matching process
  }
  return stopped;
}

export async function launchDesktop(profile: Profile): Promise<void> {
  fs.mkdirSync(profile.baseDir, { recursive: true });
  fs.writeFileSync(path.join(profile.baseDir, ".orch-port"), String(profile.port));

  // Stop any running headless server for this profile, ignoring errors
  try {
    await stopHeadless(profile).catch(err => {
      console.warn(`Failed to stop headless for profile ${profile.label}: ${err.message}`);
    });
  } catch (err) {
    console.warn(`Exception while stopping headless for profile ${profile.label}: ${err}`);
  }

  // Wait until the port is no longer reachable, up to 30 seconds
  const maxAttempts = 30;
  const delayMs = 1000;
  for (let i = 0; i < maxAttempts; i++) {
    if (!(await tcpAlive(profile.port))) {
      break; // Headless server appears stopped
    }
    await new Promise(r => setTimeout(r, delayMs));
  }

  const args: string[] = [];
  if (profile.label !== "default") {
    args.push(`--user-data-dir=${path.join(profile.baseDir, "electron-userdata")}`);
  }

  const machineIdFile = profileMachineIdFile(profile);
  ensureProfileMachineId(profile);
  const isolated = isolatedMachineCommand("/opt/DeepAI Code/deepai-code", args, machineIdFile, {
    desktop: true,
  });
  const child = spawn(isolated.command, isolated.args, {
    detached: true,
    stdio: "ignore",
    env: {
      ...process.env,
      T3CODE_HOME: profile.baseDir,
      T3CODE_PORT: String(profile.port),
    },
  });
  child.unref();
}

export async function listSessions(cfg: RuntimeConfig, profile: Profile): Promise<string> {
  try {
    const { stdout, stderr } = await execFileAsync(cfg.deepaiBin, [
      "auth",
      "session",
      "list",
      "--base-dir",
      profile.baseDir,
    ]);
    return (stdout.trim() || stderr.trim());
  } catch (err) {
    return err instanceof Error ? err.message : String(err);
  }
}

export async function deleteProfile(cfg: RuntimeConfig, profile: Profile): Promise<void> {
  if (profile.label === "default") {
    throw new Error("Cannot delete the 'default' profile");
  }
  await stopHeadless(profile);
  fs.rmSync(profile.baseDir, { recursive: true, force: true });
  const active = readActiveProfile(cfg);
  if (active?.label === profile.label) {
    unpinActiveProfile(cfg);
  }
}
