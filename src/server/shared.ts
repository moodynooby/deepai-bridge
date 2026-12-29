import type { RuntimeConfig } from "../core/config.ts";
import type { FormattedAttachment } from "../core/formatting.ts";
import {
  capStr,
  classifyError,
  errorClassToHttpStatus,
  type ErrorClass,
} from "../core/health.ts";
import type { Journal } from "../core/journal.ts";
import { resolveModelAlias } from "../core/models.ts";
import type { ChatRunHandle, PoolManager } from "../core/pool.ts";
import type { TurnEvent } from "../core/ws-client.ts";

export interface ServerContext {
  cfg: RuntimeConfig;
  pool: PoolManager;
  journal: Journal;
}

const MAX_STREAM_TRACE_EVENTS = 200;

export interface StreamTraceEntry {
  at_ms: number;
  type: TurnEvent["type"];
  text_chars?: number;
  error?: string;
  stop_reason?: string;
}

export class StreamTrace {
  private readonly startedAt = performance.now();
  private readonly events: StreamTraceEntry[] = [];
  private dropped = 0;

  record(event: TurnEvent): void {
    if (this.events.length >= MAX_STREAM_TRACE_EVENTS) {
      this.dropped += 1;
      return;
    }

    const entry: StreamTraceEntry = {
      at_ms: Math.round(performance.now() - this.startedAt),
      type: event.type,
    };
    if (typeof event.text === "string") entry.text_chars = event.text.length;
    if (typeof event.error === "string") entry.error = event.error.slice(0, 512);
    if (typeof event.stopReason === "string") entry.stop_reason = event.stopReason;
    this.events.push(entry);
  }

  snapshot(): { duration_ms: number; events: StreamTraceEntry[]; dropped: number } {
    return {
      duration_ms: Math.round(performance.now() - this.startedAt),
      events: [...this.events],
      dropped: this.dropped,
    };
  }
}

export const MAX_REQUEST_BODY_BYTES = 32 * 1024 * 1024;
const MAX_LOG_BODY_CHARS = 64 * 1024;

export function bodyLogFields(
  cfg: RuntimeConfig,
  requestBody?: string,
  responseBody?: string,
): Record<string, string> {
  if (!cfg.logBodies) return {};
  return {
    ...(requestBody !== undefined ? { req_body: capStr(requestBody, MAX_LOG_BODY_CHARS) } : {}),
    ...(responseBody !== undefined ? { resp_body: capStr(responseBody, MAX_LOG_BODY_CHARS) } : {}),
  };
}

export function jsonResponse(data: unknown, status = 200, corsOrigin = "*"): Response {
  return new Response(JSON.stringify(data), {
    status,
    headers: {
      "Content-Type": "application/json",
      "Access-Control-Allow-Origin": corsOrigin,
      "Access-Control-Allow-Headers": "Content-Type, Authorization, X-API-Key, anthropic-version",
      "Access-Control-Allow-Methods": "GET, POST, PUT, PATCH, DELETE, OPTIONS",
    },
  });
}

export function sseHeaders(corsOrigin: string): Record<string, string> {
  return {
    "Content-Type": "text/event-stream; charset=utf-8",
    "Cache-Control": "no-cache",
    Connection: "keep-alive",
    "Access-Control-Allow-Origin": corsOrigin,
  };
}

export type ParsedJsonBody =
  | { ok: true; rawBody: string; body: Record<string, unknown> }
  | { ok: false; status: number; type: string; code?: string; message: string; rawBody?: string };

export async function parseJsonBody(
  req: Request,
  maxBytes = MAX_REQUEST_BODY_BYTES,
): Promise<ParsedJsonBody> {
  let rawBody: string;
  try {
    rawBody = await req.text();
  } catch (err) {
    return {
      ok: false,
      status: 400,
      type: "invalid_request_error",
      message: String(err),
    };
  }

  if (Buffer.byteLength(rawBody, "utf8") > maxBytes) {
    return {
      ok: false,
      status: 400,
      type: "invalid_request_error",
      code: "context_length_exceeded",
      message: `Body exceeds ${Math.round(maxBytes / (1024 * 1024))} MB`,
      rawBody,
    };
  }

  try {
    const body = JSON.parse(rawBody) as Record<string, unknown>;
    return { ok: true, rawBody, body };
  } catch (err) {
    const msg = err instanceof Error ? err.message : String(err);
    return {
      ok: false,
      status: 400,
      type: "invalid_request_error",
      message: `Invalid JSON body: ${msg}`,
      rawBody,
    };
  }
}

export function resolveRequestModel(
  cfg: RuntimeConfig,
  body: Record<string, unknown>,
): { requestedModel: string; resolvedModel: string } {
  const requestedModel =
    typeof body.model === "string" && body.model.trim() ? body.model.trim() : cfg.defaultModel;
  const resolvedModel = resolveModelAlias(cfg, requestedModel);
  return { requestedModel, resolvedModel };
}

export type StartRunResult =
  | { ok: true; handle: ChatRunHandle }
  | { ok: false; status: number; cls: ErrorClass; type: string; message: string };

export async function startRun(
  ctx: ServerContext,
  params: {
    route: string;
    requestedModel: string;
    resolvedModel: string;
    text: string;
    attachments: FormattedAttachment[];
    hasTools: boolean;
    toolNames: string[];
    requestBody?: string;
    signal?: AbortSignal;
    t0: number;
  },
): Promise<StartRunResult> {
  if (ctx.cfg.strictTools && params.hasTools) {
    const entries = ctx.pool.getProfilesAndClients();
    if (entries.length === 0 || entries.every((e) => ctx.pool.health.isMarked(e.profile.label))) {
      const message = `no tool-capable DeepAI profile for model ${params.resolvedModel}`;
      ctx.journal.write({
        route: params.route,
        model: params.requestedModel,
        resolved_model: params.resolvedModel,
        tools_offered: params.toolNames,
        error: message,
        ms: Date.now() - params.t0,
        status: 503,
        ...bodyLogFields(ctx.cfg, params.requestBody),
      });
      return {
        ok: false,
        status: 503,
        cls: "error",
        type: "deepai_tool_key_unavailable",
        message,
      };
    }
  }

  try {
    const handle = await ctx.pool.startWithFailover(
      params.resolvedModel,
      params.text,
      params.attachments,
      params.hasTools,
      params.signal,
    );
    return { ok: true, handle };
  } catch (err) {
    const message = err instanceof Error ? err.message : String(err);
    const cls = classifyError(message);
    const status = errorClassToHttpStatus(cls);
    const attempts = (err as { attempts?: unknown }).attempts ?? [];
    ctx.journal.write({
      route: params.route,
      model: params.requestedModel,
      resolved_model: params.resolvedModel,
      tools_offered: params.toolNames,
      attempts,
      error: message,
      error_class: cls,
      ms: Date.now() - params.t0,
      status,
      ...bodyLogFields(ctx.cfg, params.requestBody),
    });
    return {
      ok: false,
      status,
      cls,
      type: cls === "error" ? "orch_bridge_error" : cls,
      message,
    };
  }
}

export async function* iterRunEvents(handle: ChatRunHandle): AsyncGenerator<TurnEvent> {
  if (handle.firstEvent) {
    yield handle.firstEvent;
    if (handle.firstEvent.type === "done" || handle.firstEvent.type === "error") {
      return;
    }
  }
  for await (const ev of handle.events) {
    yield ev;
    if (ev.type === "done" || ev.type === "error") {
      return;
    }
  }
}

export async function collectRun(
  handle: ChatRunHandle,
): Promise<{ text: string; reasoning: string; error: string | null }> {
  const textAcc: string[] = [];
  const reasoningAcc: string[] = [];
  let error: string | null = null;
  try {
    for await (const ev of iterRunEvents(handle)) {
      if (ev.type === "delta" && ev.text) textAcc.push(ev.text);
      else if (ev.type === "thought" && ev.text) reasoningAcc.push(ev.text);
      else if (ev.type === "error") error = ev.error ?? "Run failed";
    }
  } finally {
    handle.release();
  }
  return {
    text: textAcc.join(""),
    reasoning: reasoningAcc.join(""),
    error,
  };
}
