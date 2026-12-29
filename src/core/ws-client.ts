import { execFile } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { promisify } from "node:util";
import { issueSession, revokeSession } from "./auth.ts";
import { homeDir } from "./config.ts";
import type { FormattedAttachment } from "./formatting.ts";

const execFileAsync = promisify(execFile);

export const TERMINAL_RUN_STATUSES = new Set([
  "completed",
  "failed",
  "interrupted",
  "cancelled",
]);

export interface TurnEvent {
  type: "delta" | "thought" | "tool_call" | "tool_call_update" | "permission_request" | "done" | "error";
  text?: string;
  stopReason?: string;
  error?: string;
  payload?: Record<string, unknown>;
}

interface PendingRpc {
  resolve: (value: Record<string, unknown>) => void;
  reject: (err: Error) => void;
  timer: ReturnType<typeof setTimeout>;
}

export interface WsClientOptions {
  deepaiBin: string;
  baseDir: string;
  wsUrl: string;
  label: string;
  scopes: string[];
  rpcTimeoutMs: number;
  onLog?: (msg: string) => void;
}

export class DeepAIWsClient {
  opts: WsClientOptions;
  ws: WebSocket | null;
  authSessionId: string | null;
  connectPromise: Promise<void> | null;
  rpcWaiters: Map<string, PendingRpc>;
  subHandlers: Map<string, (msg: Record<string, unknown>) => void>;
  projectsByRoot: Map<string, string>;
  defaultProjectId: string;

  constructor(opts: WsClientOptions) {
    this.opts = opts;
    this.ws = null;
    this.authSessionId = null;
    this.connectPromise = null;
    this.rpcWaiters = new Map();
    this.subHandlers = new Map();
    this.projectsByRoot = new Map();
    this.defaultProjectId = "";
  }

  isConnected(): boolean {
    return this.ws !== null && this.ws.readyState === WebSocket.OPEN;
  }

  async ensureConnected(): Promise<void> {
    if (this.isConnected()) return;
    if (this.connectPromise) return await this.connectPromise;
    this.connectPromise = this.connectInner().finally(() => {
      this.connectPromise = null;
    });
    return await this.connectPromise;
  }

  async connectInner(): Promise<void> {
    const { token, sessionId } = await issueSession(
      this.opts.deepaiBin,
      this.opts.baseDir,
      this.opts.label,
      this.opts.scopes,
    );
    this.authSessionId = sessionId;

    let ws: WebSocket;
    try {
      // Both Bun and Node 26 accept `{ headers }` on WebSocket constructor.
      const WsCtor = WebSocket as unknown as new (
        url: string,
        opts?: { headers?: Record<string, string> },
      ) => WebSocket;
      ws = new WsCtor(this.opts.wsUrl, {
        headers: { Authorization: `Bearer ${token}` },
      });
    } catch (err) {
      await revokeSession(this.opts.deepaiBin, this.opts.baseDir, sessionId);
      this.authSessionId = null;
      throw err;
    }

    await new Promise<void>((resolve, reject) => {
      let settled = false;
      const timer = setTimeout(() => {
        if (settled) return;
        settled = true;
        try {
          ws.close();
        } catch {
          // ignore
        }
        reject(new Error(`WS connect timeout (${this.opts.wsUrl})`));
      }, 10_000);

      ws.addEventListener("open", () => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        resolve();
      });
      ws.addEventListener("error", (ev) => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        const msg = ev instanceof ErrorEvent && ev.message ? ev.message : "WebSocket connect error";
        reject(new Error(`WS connect failed (${this.opts.wsUrl}): ${msg}`));
      });
    }).catch(async (err) => {
      await revokeSession(this.opts.deepaiBin, this.opts.baseDir, sessionId);
      this.authSessionId = null;
      throw err;
    });

    this.ws = ws;

    ws.addEventListener("message", (ev) => {
      this.onMessage(ev.data);
    });
    ws.addEventListener("close", () => {
      this.onDisconnect("WebSocket closed by peer");
    });
    ws.addEventListener("error", () => {
      // close event handles cleanup
    });

    try {
      await this.refreshProjects();
    } catch (err) {
      await this.close();
      throw err;
    }
  }

  onMessage(raw: unknown): void {
    let msg: Record<string, unknown>;
    try {
      msg = JSON.parse(typeof raw === "string" ? raw : String(raw)) as Record<string, unknown>;
    } catch {
      return;
    }
    const tag = typeof msg._tag === "string" ? msg._tag : "";
    const rid = typeof msg.requestId === "string" ? msg.requestId : "";

    if (tag === "Chunk" && rid) {
      this.sendRaw({ _tag: "Ack", requestId: rid });
      const waiter = this.rpcWaiters.get(rid);
      if (waiter) {
        clearTimeout(waiter.timer);
        this.rpcWaiters.delete(rid);
        waiter.resolve(msg);
        return;
      }
      const sub = this.subHandlers.get(rid);
      if (sub) sub(msg);
    } else if (tag === "Exit" && rid) {
      const waiter = this.rpcWaiters.get(rid);
      if (waiter) {
        clearTimeout(waiter.timer);
        this.rpcWaiters.delete(rid);
        waiter.resolve(msg);
      }
    } else if (tag === "Defect") {
      this.opts.onLog?.(`WS Defect: ${JSON.stringify(msg)}`);
    }
  }

  onDisconnect(reason: string): void {
    this.ws = null;
    for (const [, waiter] of this.rpcWaiters.entries()) {
      clearTimeout(waiter.timer);
      waiter.reject(new Error(reason));
    }
    this.rpcWaiters.clear();
    const errMsg = { _tag: "Error", error: reason };
    for (const [, sub] of this.subHandlers.entries()) {
      sub(errMsg);
    }
    this.subHandlers.clear();
  }

  sendRaw(payload: Record<string, unknown>): void {
    if (!this.ws || this.ws.readyState !== WebSocket.OPEN) {
      throw new Error("WebSocket not connected");
    }
    this.ws.send(JSON.stringify(payload));
  }

  async callRpc(tag: string, payload: Record<string, unknown>): Promise<Record<string, unknown>> {
    const rid = crypto.randomUUID();
    return await new Promise<Record<string, unknown>>((resolve, reject) => {
      const timer = setTimeout(() => {
        this.rpcWaiters.delete(rid);
        reject(new Error(`RPC timeout waiting for ${tag}`));
      }, this.opts.rpcTimeoutMs);

      this.rpcWaiters.set(rid, { resolve, reject, timer });
      try {
        this.sendRaw({ _tag: "Request", id: rid, tag, payload, headers: [] });
      } catch (err) {
        clearTimeout(timer);
        this.rpcWaiters.delete(rid);
        reject(err instanceof Error ? err : new Error(String(err)));
      }
    });
  }

  async call(tag: string, payload: Record<string, unknown>): Promise<Record<string, unknown>> {
    await this.ensureConnected();
    return await this.callRpc(tag, payload);
  }

  subscribe(
    tag: string,
    payload: Record<string, unknown>,
    handler: (msg: Record<string, unknown>) => void,
  ): string {
    const subId = crypto.randomUUID();
    this.subHandlers.set(subId, handler);
    try {
      this.sendRaw({ _tag: "Request", id: subId, tag, payload, headers: [] });
    } catch (err) {
      this.subHandlers.delete(subId);
      throw err;
    }
    return subId;
  }

  unsubscribe(subId: string): void {
    this.subHandlers.delete(subId);
  }

  async refreshProjects(): Promise<void> {
    // subscribeShell is a long-lived subscription, not a one-shot RPC; it may not
    // respond via callRpc. Try it first, then fall back to getSnapshot.
    try {
      const msg = await this.callRpc("orchestration.subscribeShell", {});
      const values = Array.isArray(msg.values) ? msg.values : [];
      for (const v of values) {
        if (!v || typeof v !== "object") continue;
        const vObj = v as Record<string, unknown>;
        if (vObj.kind !== "snapshot") continue;
        const snap = vObj.snapshot as { projects?: Array<{ id?: string; workspaceRoot?: string }> } | undefined;
        const projects = Array.isArray(snap?.projects) ? snap.projects : [];
        for (const p of projects) {
          if (p.id && !this.defaultProjectId) this.defaultProjectId = p.id;
          if (p.id && p.workspaceRoot) {
            this.projectsByRoot.set(safeRealpath(p.workspaceRoot), p.id);
          }
        }
        break;
      }
      if (this.defaultProjectId) return;
    } catch {
      // subscribeShell did not respond as a one-shot RPC; fall through to getSnapshot
    }
    try {
      const snap = await this.callRpc("orchestration.getSnapshot", {});
      const exit = snap.exit as { value?: { projects?: Array<{ id?: string }> } } | undefined;
      const projects = Array.isArray(exit?.value?.projects) ? exit.value.projects : [];
      for (const p of projects) {
        if (p.id && !this.defaultProjectId) this.defaultProjectId = p.id;
      }
    } catch {
      // getSnapshot also unavailable; projects will be resolved on demand
    }
  }

  async ensureDefaultProject(): Promise<string> {
    await this.ensureConnected();
    if (this.defaultProjectId) return this.defaultProjectId;

    const cwd = process.cwd() !== "/" ? process.cwd() : homeDir();
    const title = path.basename(cwd) || "bridge";
    // project add may fail if a project already exists for this cwd/base-dir;
    // fall through to getSnapshot to discover the existing project id.
    try {
      await execFileAsync(
        this.opts.deepaiBin,
        ["project", "add", "--base-dir", this.opts.baseDir, "--title", title, cwd],
        { timeout: 15_000 },
      );
    } catch {
      // ignore — project may already exist
    }

    const snap = await this.callRpc("orchestration.getSnapshot", {});
    const exit = snap.exit as { value?: { projects?: Array<{ id?: string }> } } | undefined;
    const pid = exit?.value?.projects?.[0]?.id;
    if (!pid) {
      throw new Error("deepai project add succeeded but no project appeared in snapshot");
    }
    this.defaultProjectId = pid;
    return pid;
  }

  async ensureProjectForCwd(cwd: string): Promise<string> {
    await this.ensureConnected();
    const real = safeRealpath(cwd);
    const existing = this.projectsByRoot.get(real);
    if (existing) return existing;

    const pid = crypto.randomUUID();
    const title = path.basename(real) || "workspace";
    const res = await this.callRpc("orchestration.dispatchCommand", {
      type: "project.create",
      commandId: crypto.randomUUID(),
      projectId: pid,
      title,
      workspaceRoot: real,
      createWorkspaceRootIfMissing: false,
    });
    const exitTag = (res.exit as { _tag?: string } | undefined)?._tag;
    if (exitTag !== "Success") {
      throw new Error(`project.create failed: ${JSON.stringify(res)}`);
    }
    this.projectsByRoot.set(real, pid);
    if (!this.defaultProjectId) this.defaultProjectId = pid;
    return pid;
  }

  async close(): Promise<void> {
    const ws = this.ws;
    const sid = this.authSessionId;
    this.ws = null;
    this.authSessionId = null;
    if (ws) {
      try {
        ws.close();
      } catch {
        // ignore
      }
    }
    this.onDisconnect("WebSocket closed");
    await revokeSession(this.opts.deepaiBin, this.opts.baseDir, sid);
  }
}

export function extractEventError(et: string, pl: Record<string, unknown>): string | null {
  if (et === "turn-item.updated" && (pl.type === "error" || pl.kind === "error")) {
    const failure = (pl.failure as Record<string, unknown> | undefined) ?? {};
    const msg =
      typeof failure.message === "string"
        ? failure.message
        : typeof pl.title === "string"
          ? pl.title
          : null;
    const diag = (failure.diagnostic as Record<string, unknown> | undefined)?.detail;
    if (msg) {
      return typeof diag === "string" && diag ? `${msg} (${diag})` : msg;
    }
  }
  if (
    et === "run-attempt.updated" ||
    et === "node.updated" ||
    et === "provider-turn.updated" ||
    et === "provider-session.updated"
  ) {
    const errVal = pl.errorMessage ?? pl.error ?? pl.failureMessage ?? pl.lastError;
    if (errVal !== null && errVal !== undefined) {
      if (typeof errVal === "string" && errVal) return errVal;
      if (typeof errVal === "object" && typeof (errVal as { message?: unknown }).message === "string") {
        return String((errVal as { message: string }).message);
      }
      return JSON.stringify(errVal);
    }
  }
  return null;
}

export function serializeAttachments(attachments: FormattedAttachment[]): Array<Record<string, unknown>> {
  return attachments.map((a) => {
    if (a.type === "image") {
      if (a.data) {
        return {
          type: "image",
          mimeType: a.mimeType ?? "image/png",
          data: a.data,
        };
      }
      return { type: "image", url: a.url ?? "" };
    }
    return {
      type: "file",
      name: a.name ?? "attachment",
      data: a.data ?? "",
    };
  });
}

function safeRealpath(p: string): string {
  try {
    return fs.realpathSync(p);
  } catch {
    return p;
  }
}
