import { execFile } from "node:child_process";
import { promisify } from "node:util";

const execFileAsync = promisify(execFile);

export interface IssuedSession {
  token: string;
  sessionId: string | null;
}

export async function issueSession(
  deepaiBin: string,
  baseDir: string,
  label: string,
  scopes: string[],
): Promise<IssuedSession> {
  const envTok = process.env.DEEPAI_WS_TOKEN;
  if (envTok) return { token: envTok, sessionId: null };

  const args = [
    "auth",
    "session",
    "issue",
    "--base-dir",
    baseDir,
    "--ttl",
    "24h",
    "--label",
    label,
  ];
  for (const s of scopes) {
    args.push("--scope", s);
  }
  args.push("--json");

  const { stdout } = await execFileAsync(deepaiBin, args, { timeout: 15_000 });
  const data = JSON.parse(stdout) as { token?: string; sessionId?: string };
  if (!data.token) {
    throw new Error("Missing token in deepai auth session issue output");
  }
  return { token: data.token, sessionId: data.sessionId ?? null };
}

export async function revokeSession(
  deepaiBin: string,
  baseDir: string,
  sessionId: string | null,
): Promise<void> {
  if (!sessionId) return;
  try {
    await execFileAsync(
      deepaiBin,
      ["auth", "session", "revoke", "--base-dir", baseDir, sessionId],
      { timeout: 3_000 },
    );
  } catch {
    // best effort cleanup
  }
}
