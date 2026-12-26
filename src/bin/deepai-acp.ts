import crypto from "node:crypto";
import path from "node:path";
import readline from "node:readline";
import { loadConfig } from "../core/config.ts";
import { HealthStore } from "../core/health.ts";
import { normalizeModelForDeepAI } from "../core/models.ts";
import { PoolManager } from "../core/pool.ts";
import { type Profile } from "../core/profiles.ts";
import {
  type DeepAIWsClient,
  extractEventError,
  serializeAttachments,
  TERMINAL_RUN_STATUSES,
} from "../core/ws-client.ts";
import type { FormattedAttachment } from "../core/formatting.ts";

interface AcpSession {
  threadId: string;
  profile: Profile;
  client: DeepAIWsClient;
  model: string;
  runtimeMode: string;
  subId: string;
  activeRunId: string | null;
  msgOffsets: Map<string, number>;
  thoughtOffsets: Map<string, number>;
  seenTools: Map<string, string>;
  pendingRequests: Set<string>;
  lastError: string | null;
  promptResolve: ((stopReason: string) => void) | null;
  promptReject: ((err: Error) => void) | null;
  ephemeral: boolean;
}

const cfg = loadConfig();
const health = new HealthStore(cfg);
const pool = new PoolManager(cfg, health, {
  clientLabel: "deepai-acp-ts",
  scopes: ["orchestration:read", "orchestration:operate"],
  onLog: debugLog,
});
const sessions = new Map<string, AcpSession>();
const clientWaiters = new Map<string, { resolve: (v: Record<string, unknown>) => void; timer: ReturnType<typeof setTimeout> }>();
let nextSrvReqId = 1;

function debugLog(msg: string): void {
  if (process.env.DEEPAI_ACP_DEBUG) {
    process.stderr.write(`[deepai-acp-ts] ${msg}\n`);
  }
}

function writeAcp(payload: Record<string, unknown>): void {
  process.stdout.write(`${JSON.stringify(payload)}\n`);
}

function sendResult(id: unknown, result: unknown): void {
  writeAcp({ jsonrpc: "2.0", id, result });
}

function sendError(id: unknown, code: number, message: string): void {
  writeAcp({ jsonrpc: "2.0", id, error: { code, message } });
}

function sendUpdate(sessionId: string, update: Record<string, unknown>): void {
  writeAcp({
    jsonrpc: "2.0",
    method: "session/update",
    params: { sessionId, update },
  });
}

async function requestClient(method: string, params: Record<string, unknown>): Promise<Record<string, unknown>> {
  const id = `srv-${nextSrvReqId++}`;
  return await new Promise<Record<string, unknown>>((resolve, reject) => {
    const timer = setTimeout(() => {
      clientWaiters.delete(id);
      reject(new Error(`Timeout waiting for ACP client response to ${method}`));
    }, 120_000);
    clientWaiters.set(id, { resolve, timer });
    writeAcp({ jsonrpc: "2.0", id, method, params });
  });
}

function connectHealthyProfile(): Promise<{ profile: Profile; client: DeepAIWsClient }> {
  return pool.connectHealthyProfile();
}

function extractPromptContent(blocks: unknown): { text: string; attachments: FormattedAttachment[] } {
  const attachments: FormattedAttachment[] = [];
  if (typeof blocks === "string") return { text: blocks, attachments };
  if (!Array.isArray(blocks)) return { text: "", attachments };
  const parts: string[] = [];
  for (const b of blocks) {
    if (!b || typeof b !== "object") continue;
    const obj = b as Record<string, unknown>;
    const type = String(obj.type ?? "");
    if (type === "text" && typeof obj.text === "string") {
      parts.push(obj.text);
    } else if (type === "resource" && obj.resource && typeof obj.resource === "object") {
      const res = obj.resource as Record<string, unknown>;
      if (typeof res.text === "string") {
        const uri = typeof res.uri === "string" ? res.uri : "";
        parts.push(uri ? `[${uri}]\n${res.text}` : res.text);
      }
    } else if (type === "image" && typeof obj.data === "string") {
      const mimeType = typeof obj.mimeType === "string" ? obj.mimeType : "image/png";
      attachments.push({ type: "image", mimeType, data: obj.data });
      parts.push(`[Image attached: ${mimeType}]`);
    }
  }
  return { text: parts.join("\n").trim(), attachments };
}

function subscribeSession(sess: AcpSession): void {
  if (sess.subId) sess.client.unsubscribe(sess.subId);
  sess.subId = sess.client.subscribe(
    "orchestration.subscribeThread",
    { threadId: sess.threadId, requestCompletionMarker: true },
    (msg) => {
      if (msg._tag === "Error") {
        const err = new Error(String(msg.error ?? "DeepAI WebSocket closed"));
        if (sess.promptReject) {
          const rej = sess.promptReject;
          sess.promptResolve = null;
          sess.promptReject = null;
          rej(err);
        }
        return;
      }
      const values = Array.isArray(msg.values) ? msg.values : [];
      for (const v of values) {
        if (!v || typeof v !== "object") continue;
        const vObj = v as Record<string, unknown>;
        if (vObj.kind !== "event") continue;
        const ev = (vObj.event as Record<string, unknown> | undefined) ?? {};
        const et = String(ev.type ?? "");
        const pl = (ev.payload as Record<string, unknown> | undefined) ?? {};

        const errStr = extractEventError(et, pl);
        if (errStr) sess.lastError = errStr;

        if (et === "message.updated" && pl.createdBy === "agent") {
          const mid = String(pl.id ?? "");
          const text = typeof pl.text === "string" ? pl.text : "";
          const prev = sess.msgOffsets.get(mid) ?? 0;
          if (text.length > prev) {
            sess.msgOffsets.set(mid, text.length);
            sendUpdate(sess.threadId, {
              sessionUpdate: "agent_message_chunk",
              content: { type: "text", text: text.slice(prev) },
            });
          }
        } else if (et === "turn-item.updated") {
          const itype = String(pl.type ?? pl.kind ?? "");
          const iid = String(pl.id ?? "");
          if (itype === "reasoning" || itype === "thinking") {
            const text = typeof pl.text === "string" ? pl.text : "";
            const prev = sess.thoughtOffsets.get(iid) ?? 0;
            if (text.length > prev) {
              sess.thoughtOffsets.set(iid, text.length);
              sendUpdate(sess.threadId, {
                sessionUpdate: "agent_thought_chunk",
                content: { type: "text", text: text.slice(prev) },
              });
            }
          } else if (itype === "tool_call") {
            const status = String(pl.status ?? "in_progress");
            const prevStatus = sess.seenTools.get(iid);
            if (!prevStatus) {
              sess.seenTools.set(iid, status);
              sendUpdate(sess.threadId, {
                sessionUpdate: "tool_call",
                toolCallId: iid,
                title: String(pl.toolName ?? pl.title ?? pl.name ?? "tool"),
                status: status === "running" ? "in_progress" : status,
                rawInput: pl.input ?? pl.arguments ?? null,
              });
            } else if (prevStatus !== status) {
              sess.seenTools.set(iid, status);
              sendUpdate(sess.threadId, {
                sessionUpdate: "tool_call_update",
                toolCallId: iid,
                status: ["done", "completed", "succeeded"].includes(status) ? "completed" : status,
                rawOutput: pl.output ?? pl.result ?? null,
              });
            }
          }
        } else if (et === "runtime-request.updated" && pl.status === "pending") {
          const rid = String(pl.id ?? pl.requestId ?? "");
          if (rid && !sess.pendingRequests.has(rid)) {
            sess.pendingRequests.add(rid);
            void handlePermission(sess, rid, pl);
          }
        } else if (et === "run.updated") {
          const status = String(pl.status ?? "");
          if (status === "running" && typeof pl.id === "string") {
            sess.activeRunId = pl.id;
          } else if (TERMINAL_RUN_STATUSES.has(status)) {
            if (typeof pl.id === "string" && sess.activeRunId === pl.id) {
              sess.activeRunId = null;
            }
            if (sess.promptResolve && sess.promptReject) {
              const res = sess.promptResolve;
              const rej = sess.promptReject;
              sess.promptResolve = null;
              sess.promptReject = null;
              if (status === "failed" && sess.msgOffsets.size === 0) {
                rej(new Error(sess.lastError ?? `DeepAI run failed (${sess.model})`));
              } else {
                res(status === "interrupted" || status === "cancelled" ? "cancelled" : "end_turn");
              }
            }
          }
        }
      }
    },
  );
}

async function handlePermission(
  sess: AcpSession,
  reqId: string,
  pl: Record<string, unknown>,
): Promise<void> {
  let decision = "cancel";
  try {
    const resp = await requestClient("session/request_permission", {
      sessionId: sess.threadId,
      toolCall: {
        toolCallId: reqId,
        title: String(pl.prompt ?? pl.title ?? pl.requestKind ?? "Tool execution"),
        kind: "execute",
        status: "pending",
        rawInput: pl.detail ?? pl.input ?? pl.args ?? pl,
      },
      options: [
        { optionId: "allow_once", name: "Allow once", kind: "allow_once" },
        { optionId: "allow_always", name: "Allow for session", kind: "allow_always" },
        { optionId: "reject_once", name: "Reject", kind: "reject_once" },
      ],
    });
    const outcome = (resp.result as { outcome?: { outcome?: string; optionId?: string } } | undefined)?.outcome;
    if (outcome?.outcome === "selected") {
      if (outcome.optionId === "allow_once") decision = "accept";
      else if (outcome.optionId === "allow_always") decision = "acceptForSession";
      else if (outcome.optionId === "reject_once") decision = "decline";
    }
  } catch (err) {
    debugLog(`Permission request error: ${String(err)}`);
  }

  await sess.client
    .call("orchestration.dispatchCommand", {
      type: "runtime-request.respond",
      commandId: crypto.randomUUID(),
      threadId: sess.threadId,
      requestId: reqId,
      decision,
    })
    .catch(() => {});
}

async function handleMessage(msg: Record<string, unknown>): Promise<void> {
  if (!("method" in msg) && "id" in msg) {
    const key = String(msg.id);
    const waiter = clientWaiters.get(key);
    if (waiter) {
      clearTimeout(waiter.timer);
      clientWaiters.delete(key);
      waiter.resolve(msg);
    }
    return;
  }

  const method = String(msg.method ?? "");
  const id = msg.id;
  const params = (msg.params as Record<string, unknown> | undefined) ?? {};

  try {
    switch (method) {
      case "initialize": {
        sendResult(id, {
          protocolVersion: 1,
          agentCapabilities: {
            loadSession: true,
            promptCapabilities: {
              image: true,
              audio: false,
              embeddedContext: true,
            },
          },
          agentInfo: {
            name: "deepai-acp-ts",
            title: "DeepAI Code (Pi) ACP v2",
            version: "0.2.0",
          },
        });
        return;
      }

      case "authenticate": {
        await connectHealthyProfile();
        sendResult(id, {});
        return;
      }

      case "session/new": {
        const { profile, client } = await connectHealthyProfile();
        const cwd =
          typeof params.cwd === "string" && params.cwd.trim() ? params.cwd : process.cwd();
        const model = normalizeModelForDeepAI(
          typeof params.model === "string" ? params.model : "",
          process.env.DEEPAI_ACP_MODEL || cfg.defaultModel,
        );
        const runtimeMode =
          typeof params.mode === "string" && params.mode.trim()
            ? params.mode
            : cfg.acpRuntimeMode;
        const projectId = await client.ensureProjectForCwd(cwd);
        const tid = crypto.randomUUID();
        const launch = await client.call("orchestration.launchThread", {
          commandId: crypto.randomUUID(),
          threadId: tid,
          projectId,
          title: `ACP: ${path.basename(cwd) || "session"}`,
          generateTitle: false,
          modelSelection: { instanceId: "deepai", model },
          runtimeMode,
          interactionMode: "default",
          workspaceStrategy: { type: "root" },
        });
        if ((launch.exit as { _tag?: string } | undefined)?._tag !== "Success") {
          throw new Error(`launchThread failed: ${JSON.stringify(launch)}`);
        }

        const sess: AcpSession = {
          threadId: tid,
          profile,
          client,
          model,
          runtimeMode,
          subId: "",
          activeRunId: null,
          msgOffsets: new Map(),
          thoughtOffsets: new Map(),
          seenTools: new Map(),
          pendingRequests: new Set(),
          lastError: null,
          promptResolve: null,
          promptReject: null,
          ephemeral: params.ephemeral === true,
        };
        sessions.set(tid, sess);
        subscribeSession(sess);
        sendResult(id, { sessionId: tid, model, profile: profile.label });
        return;
      }

      case "session/load": {
        const tid = String(params.sessionId ?? "").trim();
        if (!tid) {
          sendError(id, -32602, "Missing sessionId");
          return;
        }
        const existing = sessions.get(tid);
        if (existing) {
          await existing.client.ensureConnected();
          subscribeSession(existing);
          sendResult(id, { sessionId: tid, loaded: true });
          return;
        }
        const { profile, client } = await connectHealthyProfile();
        const sess: AcpSession = {
          threadId: tid,
          profile,
          client,
          model: normalizeModelForDeepAI("", process.env.DEEPAI_ACP_MODEL || cfg.defaultModel),
          runtimeMode: cfg.acpRuntimeMode,
          subId: "",
          activeRunId: null,
          msgOffsets: new Map(),
          thoughtOffsets: new Map(),
          seenTools: new Map(),
          pendingRequests: new Set(),
          lastError: null,
          promptResolve: null,
          promptReject: null,
          ephemeral: false,
        };
        sessions.set(tid, sess);
        subscribeSession(sess);
        sendResult(id, { sessionId: tid, loaded: true, profile: profile.label });
        return;
      }

      case "session/set_model": {
        const sid = String(params.sessionId ?? "");
        const sess = sessions.get(sid);
        if (!sess) {
          sendError(id, -32602, `Unknown sessionId: ${sid}`);
          return;
        }
        sess.model = normalizeModelForDeepAI(
          typeof params.modelId === "string" ? params.modelId : String(params.model ?? ""),
          sess.model,
        );
        sendResult(id, { model: sess.model });
        return;
      }

      case "session/set_mode": {
        const sid = String(params.sessionId ?? "");
        const sess = sessions.get(sid);
        if (!sess) {
          sendError(id, -32602, `Unknown sessionId: ${sid}`);
          return;
        }
        if (typeof params.modeId === "string" && params.modeId.trim()) {
          sess.runtimeMode = params.modeId.trim();
        }
        sendResult(id, { mode: sess.runtimeMode });
        return;
      }

      case "session/prompt": {
        const sid = String(params.sessionId ?? "");
        const sess = sessions.get(sid);
        if (!sess) {
          sendError(id, -32602, `Unknown sessionId: ${sid}`);
          return;
        }
        // Auto-reconnect if WS dropped between turns
        if (!sess.client.isConnected()) {
          await sess.client.ensureConnected();
          subscribeSession(sess);
        }

        const { text, attachments } = extractPromptContent(params.prompt);
        const stopPromise = new Promise<string>((resolve, reject) => {
          sess.promptResolve = resolve;
          sess.promptReject = reject;
        });

        const dispatch = await sess.client.call("orchestration.dispatchCommand", {
          type: "message.dispatch",
          createdBy: "user",
          creationSource: "web",
          commandId: crypto.randomUUID(),
          threadId: sess.threadId,
          messageId: crypto.randomUUID(),
          text,
          attachments: serializeAttachments(attachments),
          dispatchMode: { type: "start_immediately" },
        });
        if ((dispatch.exit as { _tag?: string } | undefined)?._tag !== "Success") {
          sess.promptResolve = null;
          sess.promptReject = null;
          throw new Error(`message.dispatch failed: ${JSON.stringify(dispatch)}`);
        }

        const stopReason = await stopPromise;
        sendResult(id, { stopReason });
        return;
      }

      case "session/cancel": {
        const sid = String(params.sessionId ?? "");
        const sess = sessions.get(sid);
        if (sess?.activeRunId) {
          await sess.client
            .call("orchestration.dispatchCommand", {
              type: "run.interrupt",
              commandId: crypto.randomUUID(),
              threadId: sess.threadId,
              runId: sess.activeRunId,
              reason: "ACP session/cancel",
            })
            .catch(() => {});
        }
        return;
      }

      default: {
        if (id !== undefined) sendError(id, -32601, `Method not found: ${method}`);
      }
    }
  } catch (err) {
    if (id !== undefined) {
      sendError(id, -32000, err instanceof Error ? err.message : String(err));
    }
  }
}

async function cleanup(): Promise<void> {
  for (const sess of sessions.values()) {
    if (sess.ephemeral) {
      await sess.client
        .call("orchestration.dispatchCommand", {
          type: "thread.delete",
          commandId: crypto.randomUUID(),
          threadId: sess.threadId,
        })
        .catch(() => {});
    }
  }
  await pool.closeAll();
}

const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
rl.on("line", (line) => {
  const trimmed = line.trim();
  if (!trimmed) return;
  try {
    const msg = JSON.parse(trimmed) as Record<string, unknown>;
    void handleMessage(msg);
  } catch {
    // ignore invalid JSONL frame
  }
});

rl.on("close", () => {
  void cleanup().finally(() => process.exit(0));
});
process.on("SIGINT", () => void cleanup().finally(() => process.exit(0)));
process.on("SIGTERM", () => void cleanup().finally(() => process.exit(0)));
