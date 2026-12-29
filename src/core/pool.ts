import crypto from "node:crypto";
import type { RuntimeConfig } from "./config.ts";
import type { FormattedAttachment } from "./formatting.ts";
import {
  capStr,
  classifyError,
  HealthStore,
  nowEpoch,
} from "./health.ts";
import { normalizeModelForDeepAI } from "./models.ts";
import { discoverProfiles, wsPortReachable, type Profile } from "./profiles.ts";
import {
  DeepAIWsClient,
  extractEventError,
  serializeAttachments,
  TERMINAL_RUN_STATUSES,
  type TurnEvent,
} from "./ws-client.ts";

export interface AttemptRecord {
  label: string;
  class: string;
  ms?: number;
  error?: string;
}

export interface ChatRunHandle {
  profile: Profile;
  usedModel: string;
  attempts: AttemptRecord[];
  firstEvent: TurnEvent | null;
  events: AsyncGenerator<TurnEvent>;
  release: () => void;
}

export interface HealthSnapshot {
  ok: boolean;
  mode: string;
  ws_connected: boolean;
  active_profile: string;
  strict_tools: boolean;
  models_count: number;
  denied_models: Array<{ label: string; model: string; until: number }>;
  profiles: Array<Record<string, unknown>>;
  error: string | null;
  cached_at: number;
}

class AsyncQueue<T> {
  items: T[];
  waiters: Array<(val: IteratorResult<T>) => void>;
  closed: boolean;
  closedPromise: Promise<void>;
  resolveClosed: () => void;

  constructor() {
    this.items = [];
    this.waiters = [];
    this.closed = false;
    this.resolveClosed = () => {};
    this.closedPromise = new Promise<void>((resolve) => {
      this.resolveClosed = resolve;
    });
  }

  push(item: T): void {
    if (this.closed) return;
    const waiter = this.waiters.shift();
    if (waiter) waiter({ value: item, done: false });
    else this.items.push(item);
  }

  close(): void {
    if (this.closed) return;
    this.closed = true;
    this.resolveClosed();
    while (this.waiters.length > 0) {
      const waiter = this.waiters.shift()!;
      waiter({ value: undefined as unknown as T, done: true });
    }
  }

  async next(): Promise<IteratorResult<T>> {
    if (this.items.length > 0) {
      return { value: this.items.shift()!, done: false };
    }
    if (this.closed) {
      return { value: undefined as unknown as T, done: true };
    }
    return await new Promise<IteratorResult<T>>((resolve) => {
      this.waiters.push(resolve);
    });
  }

  async *[Symbol.asyncIterator](): AsyncGenerator<T> {
    while (true) {
      const res = await this.next();
      if (res.done) return;
      yield res.value;
    }
  }
}

export interface PoolManagerOptions {
  clientLabel?: string;
  scopes?: string[];
  onLog?: (msg: string) => void;
}

export class PoolManager {
  cfg: RuntimeConfig;
  health: HealthStore;
  clients: Map<string, { profile: Profile; client: DeepAIWsClient }>;
  rrCursor: number;
  healthCache: { atMs: number; snap: HealthSnapshot } | null;
  private clientLabel: string;
  private scopes: string[];
  private onLog?: (msg: string) => void;

  constructor(cfg: RuntimeConfig, health: HealthStore, opts: PoolManagerOptions = {}) {
    this.cfg = cfg;
    this.health = health;
    this.clients = new Map();
    this.rrCursor = 0;
    this.healthCache = null;
    this.clientLabel = opts.clientLabel ?? `deepai-bridge-${cfg.bindPort}`;
    this.scopes = opts.scopes ?? ["orchestration:read", "orchestration:operate", "providers:manage"];
    this.onLog = opts.onLog;
  }

  invalidateHealthCache(): void {
    this.healthCache = null;
  }

  getProfilesAndClients(): Array<{ profile: Profile; client: DeepAIWsClient }> {
    const profiles = discoverProfiles(this.cfg);
    const out: Array<{ profile: Profile; client: DeepAIWsClient }> = [];
    for (const p of profiles) {
      const existing = this.clients.get(p.label);
      if (
        existing &&
        existing.profile.wsUrl === p.wsUrl &&
        existing.profile.baseDir === p.baseDir
      ) {
        out.push(existing);
      } else {
        if (existing) void existing.client.close();
        const client = new DeepAIWsClient({
          deepaiBin: this.cfg.deepaiBin,
          baseDir: p.baseDir,
          wsUrl: p.wsUrl,
          label: this.clientLabel,
          scopes: this.scopes,
          rpcTimeoutMs: this.cfg.rpcTimeoutMs,
          onLog: this.onLog,
        });
        const entry = { profile: p, client };
        this.clients.set(p.label, entry);
        out.push(entry);
      }
    }
    return out;
  }

  orderedEntries(
    entries: Array<{ profile: Profile; client: DeepAIWsClient }>,
  ): Array<{ profile: Profile; client: DeepAIWsClient }> {
    if (entries.length <= 1) return entries;
    const start = this.rrCursor % entries.length;
    this.rrCursor += 1;
    const out: Array<{ profile: Profile; client: DeepAIWsClient }> = [];
    for (let i = 0; i < entries.length; i += 1) {
      out.push(entries[(start + i) % entries.length]!);
    }
    return out;
  }

  async probeHealth(modelsCount: number, force = false): Promise<HealthSnapshot> {
    if (
      !force &&
      this.healthCache &&
      Date.now() - this.healthCache.atMs < this.cfg.healthCacheTtlMs
    ) {
      return { ...this.healthCache.snap, models_count: modelsCount };
    }

    const entries = this.getProfilesAndClients();
    // Parallel probe so one hung profile never blocks the rest.
    const profileResults = await Promise.all(
      entries.map(async ({ profile, client }) => {
        let ok = false;
        let error: string | null = null;
        let account: unknown = null;
        const reachable = await wsPortReachable(profile.wsUrl, 200);
        if (!reachable) {
          error = `${profile.wsUrl} not listening`;
        } else {
          try {
            await client.ensureConnected();
            ok = true;
            try {
              const res = await client.call("deepai.account", { action: "status" });
              account = (res.exit as { value?: unknown } | undefined)?.value ?? null;
            } catch {
              account = null;
            }
          } catch (err) {
            error = err instanceof Error ? err.message : String(err);
          }
        }
        const rec = this.health.getRecord(profile.label);
        return {
          label: profile.label,
          base_dir: profile.baseDir,
          port: profile.port,
          port_live: reachable,
          ws_connected: client.isConnected(),
          ok,
          error,
          account,
          health_state: rec.state || "ok",
          health_until: String(rec.until),
          health_strikes: rec.strikes,
          last_error: rec.last_error,
          last_ok: rec.last_ok,
          in_flight: this.health.inFlightCount(profile.label) > 0,
          in_flight_count: this.health.inFlightCount(profile.label),
        };
      }),
    );

    const anyOk = profileResults.some((p) => p.ok);
    const firstErr = profileResults.find((p) => p.error)?.error ?? null;
    const snap: HealthSnapshot = {
      ok: anyOk,
      mode: "official-orchestration-ts",
      ws_connected: profileResults.some((p) => p.ws_connected),
      active_profile: profileResults[0]?.label ?? "default",
      strict_tools: this.cfg.strictTools,
      models_count: modelsCount,
      denied_models: this.health.deniedModelsSnapshot(),
      profiles: profileResults,
      error: anyOk ? null : firstErr,
      cached_at: nowEpoch(),
    };
    this.healthCache = { atMs: Date.now(), snap };
    return snap;
  }

  startSingleRun(
    client: DeepAIWsClient,
    model: string,
    promptText: string,
    attachments: FormattedAttachment[],
    hasTools: boolean,
    signal?: AbortSignal,
  ): AsyncQueue<TurnEvent> {
    const queue = new AsyncQueue<TurnEvent>();

    void (async () => {
      let tid = "";
      let subId = "";
      let activeRunId: string | null = null;
      let interrupted = false;

      const onAbort = () => {
        if (interrupted || !tid || !activeRunId) return;
        interrupted = true;
        void client
          .call("orchestration.dispatchCommand", {
            type: "run.interrupt",
            commandId: crypto.randomUUID(),
            threadId: tid,
            runId: activeRunId,
            reason: "Client disconnected",
          })
          .catch(() => {});
        queue.push({ type: "error", error: "Client cancelled request" });
        queue.close();
      };
      signal?.addEventListener("abort", onAbort, { once: true });

      try {
        if (signal?.aborted) {
          queue.push({ type: "error", error: "Client cancelled request" });
          return;
        }
        const projectId = await client.ensureDefaultProject();
        tid = crypto.randomUUID();
        const normModel = normalizeModelForDeepAI(model, this.cfg.defaultModel);

        const launch = await client.call("orchestration.launchThread", {
          commandId: crypto.randomUUID(),
          threadId: tid,
          projectId,
          title: "Bridge Request",
          generateTitle: false,
          modelSelection: { instanceId: "deepai", model: normModel },
          runtimeMode: this.cfg.runtimeMode,
          interactionMode: "default",
          workspaceStrategy: { type: "root" },
        });
        if ((launch.exit as { _tag?: string } | undefined)?._tag !== "Success") {
          throw new Error(`launchThread failed: ${JSON.stringify(launch)}`);
        }

        const msgOffsets = new Map<string, number>();
        const thoughtOffsets = new Map<string, number>();
        const seenRequests = new Set<string>();
        let lastError: string | null = null;
        let finished = false;
        let turnTimer: ReturnType<typeof setTimeout> | null = null;

        const finish = (ev?: TurnEvent) => {
          if (finished) return;
          finished = true;
          if (turnTimer) clearTimeout(turnTimer);
          if (ev) queue.push(ev);
          queue.close();
        };

        const resetTurnTimer = () => {
          if (turnTimer) clearTimeout(turnTimer);
          turnTimer = setTimeout(() => {
            finish({ type: "error", error: "Timed out waiting for DeepAI Code response" });
          }, this.cfg.turnTimeoutMs);
        };

        resetTurnTimer();

        subId = client.subscribe(
          "orchestration.subscribeThread",
          { threadId: tid, requestCompletionMarker: true },
          (msg) => {
            if (finished) return;
            resetTurnTimer();
            if (msg._tag === "Error") {
              finish({ type: "error", error: String(msg.error ?? "Unknown WS error") });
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

              const extractedErr = extractEventError(et, pl);
              if (extractedErr) lastError = extractedErr;

              // Reasoning/thinking detection: check the dedicated turn-item event first,
              // then fall back to a permissive catch-all for any event whose type/kind
              // mentions reasoning or thinking and carries a text payload.
              const plType = String(pl.type ?? "");
              const plKind = String(pl.kind ?? "");
              const isReasoningEvent =
                /reasoning|thinking/i.test(et) ||
                /reasoning|thinking/i.test(plType) ||
                /reasoning|thinking/i.test(plKind);

              if (et === "message.updated" && pl.createdBy === "agent") {
                const mid = String(pl.id ?? "");
                const text = typeof pl.text === "string" ? pl.text : "";
                const prev = msgOffsets.get(mid) ?? 0;
                if (text.length > prev) {
                  msgOffsets.set(mid, text.length);
                  queue.push({ type: "delta", text: text.slice(prev) });
                }
              } else if (
                et === "turn-item.updated" &&
                (pl.type === "reasoning" || pl.kind === "reasoning" || pl.type === "thinking" || pl.kind === "thinking")
              ) {
                const iid = String(pl.id ?? "");
                const text = typeof pl.text === "string" ? pl.text : "";
                const prev = thoughtOffsets.get(iid) ?? 0;
                if (text.length > prev) {
                  thoughtOffsets.set(iid, text.length);
                  queue.push({ type: "thought", text: text.slice(prev) });
                }
              } else if (isReasoningEvent && !et.startsWith("message.")) {
                const iid = String(pl.id ?? pl.itemId ?? et);
                const text = typeof pl.text === "string" ? pl.text : typeof pl.content === "string" ? pl.content : "";
                if (text) {
                  const prev = thoughtOffsets.get(iid) ?? 0;
                  if (text.length > prev) {
                    thoughtOffsets.set(iid, text.length);
                    queue.push({ type: "thought", text: text.slice(prev) });
                  }
                }
              } else if (et === "runtime-request.updated" && pl.status === "pending") {
                const reqId = String(pl.id ?? pl.requestId ?? "");
                if (reqId && !seenRequests.has(reqId)) {
                  seenRequests.add(reqId);
                  const decision = hasTools ? "decline" : "accept";
                  void client
                    .call("orchestration.dispatchCommand", {
                      type: "runtime-request.respond",
                      commandId: crypto.randomUUID(),
                      threadId: tid,
                      requestId: reqId,
                      decision,
                    })
                    .catch(() => {});
                }
              } else if (et === "run.updated") {
                const status = String(pl.status ?? "");
                if (status === "running" && typeof pl.id === "string") {
                  activeRunId = pl.id;
                } else if (TERMINAL_RUN_STATUSES.has(status)) {
                  if (status === "failed" && msgOffsets.size === 0) {
                    finish({
                      type: "error",
                      error: lastError ?? `DeepAI Code run failed for model ${normModel}`,
                    });
                  } else {
                    finish({ type: "done", stopReason: status });
                  }
                  return;
                }
              }
            }
          },
        );

        const dispatch = await client.call("orchestration.dispatchCommand", {
          type: "message.dispatch",
          createdBy: "user",
          creationSource: "web",
          commandId: crypto.randomUUID(),
          threadId: tid,
          messageId: crypto.randomUUID(),
          text: promptText,
          attachments: serializeAttachments(attachments),
          dispatchMode: { type: "start_immediately" },
        });
        if ((dispatch.exit as { _tag?: string } | undefined)?._tag !== "Success") {
          throw new Error(`message.dispatch failed: ${JSON.stringify(dispatch)}`);
        }

        // Event-driven wait until the subscription finishes (no polling loop).
        await queue.closedPromise;
      } catch (err) {
        queue.push({
          type: "error",
          error: err instanceof Error ? err.message : String(err),
        });
      } finally {
        signal?.removeEventListener("abort", onAbort);
        if (subId) client.unsubscribe(subId);
        if (tid) {
          void client
            .call("orchestration.dispatchCommand", {
              type: "thread.delete",
              commandId: crypto.randomUUID(),
              threadId: tid,
            })
            .catch(() => {});
        }
        queue.close();
      }
    })();

    return queue;
  }

  async startWithFailover(
    model: string,
    promptText: string,
    attachments: FormattedAttachment[],
    hasTools: boolean,
    signal?: AbortSignal,
  ): Promise<ChatRunHandle> {
    const attempts: AttemptRecord[] = [];
    try {
      return await this.failoverForModel(model, promptText, attachments, hasTools, attempts, signal);
    } catch (firstErr) {
      const fb = this.cfg.fallbackModel;
      if (fb && fb !== model && classifyError(String(firstErr)) !== "context_exceeded") {
        return await this.failoverForModel(fb, promptText, attachments, hasTools, attempts, signal);
      }
      throw Object.assign(firstErr instanceof Error ? firstErr : new Error(String(firstErr)), {
        attempts,
      });
    }
  }

  async failoverForModel(
    model: string,
    promptText: string,
    attachments: FormattedAttachment[],
    hasTools: boolean,
    attempts: AttemptRecord[],
    signal?: AbortSignal,
  ): Promise<ChatRunHandle> {
    const entries = this.getProfilesAndClients();
    if (entries.length === 0) {
      throw new Error("No DeepAI Code profiles configured");
    }

    const queueMs = Math.max(0, this.cfg.queueTimeoutSeconds) * 1000;
    const deadline = Date.now() + queueMs;
    const attempted = new Set<string>();
    const busyUntil = new Map<string, number>();
    let lastError: string | null = null;

    while (true) {
      if (signal?.aborted) throw new Error("Client cancelled request");
      const ordered = this.orderedEntries(entries);
      const allMarked = ordered.every((e) => this.health.isMarked(e.profile.label));
      let anyBusy = false;

      for (const { profile, client } of ordered) {
        const label = profile.label;
        if (!allMarked && this.health.isMarked(label)) {
          if (!attempted.has(label)) attempts.push({ label, class: "skipped_marked" });
          continue;
        }
        if (this.health.isModelDenied(label, model)) {
          if (!attempted.has(label)) attempts.push({ label, class: "skipped_model_missing" });
          continue;
        }
        if (!(await wsPortReachable(profile.wsUrl, 200))) {
          if (!attempted.has(label)) attempts.push({ label, class: "skipped_unreachable" });
          continue;
        }
        if ((busyUntil.get(label) ?? 0) > Date.now()) {
          anyBusy = true;
          continue;
        }
        if (attempted.has(label)) continue;

        const release = this.health.tryAcquire(label);
        if (!release) {
          anyBusy = true;
          continue;
        }

        attempted.add(label);
        const t0 = Date.now();
        const queue = this.startSingleRun(client, model, promptText, attachments, hasTools, signal);
        const firstRes = await queue.next();
        const ms = Date.now() - t0;

        if (firstRes.done) {
          release();
          attempts.push({ label, class: "error", ms, error: "Run exited without events" });
          lastError = "Run exited without events";
          continue;
        }

        const first = firstRes.value;
        if (first.type === "error") {
          release();
          const errMsg = first.error ?? "Unknown error";
          const cls = classifyError(errMsg);
          attempts.push({ label, class: cls, ms, error: capStr(errMsg, 256) });
          if (cls === "quota") {
            // Quota/daily-limit is per-model, not per-profile: mark only this
            // model as denied so other models can still use this profile.
            this.health.markModelDenied(label, model);
          } else if (cls === "overload") {
            this.health.markFailure(label, cls, errMsg);
          } else if (cls === "model_missing") {
            this.health.markModelDenied(label, model);
          } else if (cls === "session_busy") {
            busyUntil.set(label, Date.now() + 5_000);
            anyBusy = true;
          } else if (cls === "context_exceeded") {
            throw new Error(errMsg);
          }
          lastError = errMsg;
          continue;
        }

        this.health.markOk(label);
        attempts.push({ label, class: "ok", ms });
        return {
          profile,
          usedModel: model,
          attempts,
          firstEvent: first,
          events: queue[Symbol.asyncIterator](),
          release,
        };
      }

      if (anyBusy && queueMs > 0 && Date.now() < deadline) {
        const remaining = deadline - Date.now();
        await this.health.waitForRelease(Math.min(2_000, remaining));
        continue;
      }
      break;
    }

    throw new Error(lastError ?? "All DeepAI Code profiles unavailable or busy");
  }

  /** Connects to the first healthy, live profile (with failover across configured accounts). */
  async connectHealthyProfile(): Promise<{ profile: Profile; client: DeepAIWsClient }> {
    const entries = this.getProfilesAndClients();
    const allMarked = entries.every((e) => this.health.isMarked(e.profile.label));
    let lastErr: Error | null = null;
    for (const entry of entries) {
      if (!allMarked && this.health.isMarked(entry.profile.label)) continue;
      try {
        await entry.client.ensureConnected();
        return entry;
      } catch (err) {
        const msg = err instanceof Error ? err.message : String(err);
        const cls = classifyError(msg);
        if (cls === "quota" || cls === "overload") {
          this.health.markFailure(entry.profile.label, cls, msg);
        }
        lastErr = err instanceof Error ? err : new Error(msg);
      }
    }
    throw lastErr ?? new Error("No healthy DeepAI Code profile available");
  }

  async closeAll(): Promise<void> {
    const closing: Array<Promise<void>> = [];
    for (const { client } of this.clients.values()) {
      closing.push(client.close());
    }
    this.clients.clear();
    await Promise.allSettled(closing);
  }
}
