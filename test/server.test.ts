import { describe, expect, test } from "bun:test";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { createFetchHandler } from "../src/bin/deepai-bridge.ts";
import { loadConfig } from "../src/core/config.ts";
import { HealthStore } from "../src/core/health.ts";
import { Journal } from "../src/core/journal.ts";
import { PoolManager } from "../src/core/pool.ts";
import type { ChatRunHandle } from "../src/core/pool.ts";
import type { TurnEvent } from "../src/core/ws-client.ts";

function makeCtx(apiKey = "") {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "deepai-srv-"));
  const cfg = loadConfig();
  cfg.stateFile = path.join(dir, "state.json");
  cfg.logFile = path.join(dir, "journal.jsonl");
  cfg.configFile = path.join(dir, "config.json");
  cfg.apiKey = apiKey;
  const health = new HealthStore(cfg);
  const journal = new Journal(cfg);
  const pool = new PoolManager(cfg, health);
  return { ctx: { cfg, pool, journal }, dir };
}

function installStreamHandle(ctx: ReturnType<typeof makeCtx>["ctx"], events: TurnEvent[]): void {
  const profile = {
    label: "test-profile",
    baseDir: "/tmp/test-profile",
    port: 3773,
    wsUrl: "ws://127.0.0.1:3773/ws",
  };
  const handle: ChatRunHandle = {
    profile,
    usedModel: "test-model",
    attempts: [],
    firstEvent: null,
    events: (async function* () {
      yield* events;
    })(),
    release: () => {},
  };
  ctx.pool.startWithFailover = async () => handle;
}

describe("HTTP handler", () => {
  test("handles CORS preflight and returns 400 on invalid JSON", async () => {
    const { ctx, dir } = makeCtx();
    try {
      const handler = createFetchHandler(ctx);
      const opt = await handler(new Request("http://127.0.0.1/v1/chat/completions", { method: "OPTIONS" }));
      expect(opt.status).toBe(204);
      expect(opt.headers.get("Access-Control-Allow-Origin")).toBe("*");

      const bad = await handler(
        new Request("http://127.0.0.1/v1/chat/completions", {
          method: "POST",
          body: "{not-json",
        }),
      );
      expect(bad.status).toBe(400);
    } finally {
      fs.rmSync(dir, { recursive: true, force: true });
    }
  });

  test("enforces optional API key on /v1/* endpoints", async () => {
    const { ctx, dir } = makeCtx("secret-123");
    try {
      const handler = createFetchHandler(ctx);
      const unauth = await handler(new Request("http://127.0.0.1/v1/models"));
      expect(unauth.status).toBe(401);

      const auth = await handler(
        new Request("http://127.0.0.1/v1/models", {
          headers: { Authorization: "Bearer secret-123" },
        }),
      );
      expect(auth.status).toBe(200);
    } finally {
      fs.rmSync(dir, { recursive: true, force: true });
    }
  });

  test("hot-reloads config via PATCH /api/config and exposes model aliases", async () => {
    const { ctx, dir } = makeCtx();
    try {
      const handler = createFetchHandler(ctx);
      const patch = await handler(
        new Request("http://127.0.0.1/api/config", {
          method: "PATCH",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            maxConcurrencyPerProfile: 4,
            modelAliases: { "my-alias": "deepseek-v4.1-flash" },
            logStreamEvents: true,
          }),
        }),
      );
      expect(patch.status).toBe(200);
      expect(ctx.cfg.maxConcurrencyPerProfile).toBe(4);
      expect(ctx.cfg.modelAliases["my-alias"]).toBe("deepseek-v4.1-flash");
      expect(ctx.cfg.logStreamEvents).toBe(true);

      const modelsRes = await handler(new Request("http://127.0.0.1/v1/models"));
      const modelsJson = (await modelsRes.json()) as { data: Array<{ id: string }> };
      expect(modelsJson.data.some((m) => m.id === "my-alias")).toBe(true);
      const configRes = await handler(new Request("http://127.0.0.1/api/config"));
      expect((await configRes.json()).logStreamEvents).toBe(true);
    } finally {
      fs.rmSync(dir, { recursive: true, force: true });
    }
  });

  test("logs stream event metadata only when opted in", async () => {
    const { ctx, dir } = makeCtx();
    try {
      ctx.cfg.loggingEnabled = true;
      ctx.cfg.logBodies = false;
      ctx.cfg.logStreamEvents = false;
      const handler = createFetchHandler(ctx);
      const requests = [
        {
          route: "/v1/chat/completions",
          body: {
            model: "test-model",
            stream: true,
            messages: [{ role: "user", content: "private prompt" }],
          },
        },
        {
          route: "/v1/responses",
          body: { model: "test-model", stream: true, input: "private prompt" },
        },
        {
          route: "/v1/messages",
          body: {
            model: "test-model",
            stream: true,
            max_tokens: 32,
            messages: [{ role: "user", content: "private prompt" }],
          },
        },
      ];
      const sendStream = async (route: string, body: Record<string, unknown>) => {
        installStreamHandle(ctx, [
          { type: "delta", text: "private response text" },
          { type: "error", error: "upstream socket closed" },
        ]);
        const response = await handler(
          new Request(`http://127.0.0.1${route}`, {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify(body),
          }),
        );
        await response.text();
      };

      await sendStream(requests[0]!.route, requests[0]!.body);
      expect(ctx.journal.tail(1)[0]).not.toHaveProperty("stream_trace");

      ctx.cfg.logStreamEvents = true;
      for (const request of requests) {
        await sendStream(request.route, request.body);
        const entry = ctx.journal.tail(1)[0]!;
        const trace = entry.stream_trace as {
          events: Array<Record<string, unknown>>;
          duration_ms: number;
        };
        expect(trace.events.map((event) => event.type)).toEqual(["delta", "error"]);
        expect(trace.events[0]).toHaveProperty("text_chars", 21);
        expect(trace.events[1]).toHaveProperty("error", "upstream socket closed");
        expect(trace.duration_ms).toBeGreaterThanOrEqual(0);
        expect(JSON.stringify(entry)).not.toContain("private response text");
        expect(JSON.stringify(entry)).not.toContain("private prompt");
      }
    } finally {
      fs.rmSync(dir, { recursive: true, force: true });
    }
  });

  test("logs request and response bodies for every inference route when opted in", async () => {
    const { ctx, dir } = makeCtx();
    try {
      ctx.cfg.loggingEnabled = true;
      ctx.cfg.logBodies = true;
      const handler = createFetchHandler(ctx);
      const requests = [
        {
          route: "/v1/chat/completions",
          body: {
            model: "test-model",
            messages: [{ role: "user", content: "private prompt" }],
          },
        },
        {
          route: "/v1/responses",
          body: { model: "test-model", input: "private prompt" },
        },
        {
          route: "/v1/messages",
          body: {
            model: "test-model",
            max_tokens: 32,
            messages: [{ role: "user", content: "private prompt" }],
          },
        },
      ];

      for (const request of requests) {
        for (const stream of [false, true]) {
          installStreamHandle(ctx, [
            { type: "delta", text: "logged model response" },
            { type: "done", stopReason: "completed" },
          ]);
          const response = await handler(
            new Request(`http://127.0.0.1${request.route}`, {
              method: "POST",
              headers: { "Content-Type": "application/json" },
              body: JSON.stringify({ ...request.body, stream }),
            }),
          );
          await response.text();

          const entry = ctx.journal.tail(1)[0]!;
          expect(entry.req_body).toContain("private prompt");
          expect(entry.req_body).toContain(`"stream":${stream}`);
          expect(entry.resp_body).toContain("logged model response");
        }
      }
    } finally {
      fs.rmSync(dir, { recursive: true, force: true });
    }
  });

  test("returns model tool calls to the caller instead of executing them in the bridge", async () => {
    const { ctx, dir } = makeCtx();
    try {
      ctx.cfg.loggingEnabled = true;
      ctx.cfg.logBodies = false;
      const handler = createFetchHandler(ctx);
      const toolMarkup =
        '<tool_call>{"name":"lookup","arguments":{"query":"workspace"}}</tool_call>';

      for (const stream of [false, true]) {
        installStreamHandle(ctx, [
          { type: "delta", text: toolMarkup },
          { type: "done", stopReason: "completed" },
        ]);
        const response = await handler(
          new Request("http://127.0.0.1/v1/chat/completions", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({
              model: "test-model",
              stream,
              messages: [{ role: "user", content: "Look up the workspace." }],
              tools: [
                {
                  type: "function",
                  function: { name: "lookup", description: "Search the workspace", parameters: {} },
                },
              ],
            }),
          }),
        );
        const responseText = await response.text();

        if (stream) {
          expect(responseText).toContain('"name":"lookup"');
          expect(responseText).toContain('"finish_reason":"tool_calls"');
        } else {
          const result = JSON.parse(responseText) as {
            choices: Array<{
              finish_reason: string;
              message: { tool_calls?: Array<{ function: { name: string; arguments: string } }> };
            }>;
          };
          expect(result.choices[0]!.finish_reason).toBe("tool_calls");
          expect(result.choices[0]!.message.tool_calls?.[0]?.function.name).toBe("lookup");
          expect(JSON.parse(result.choices[0]!.message.tool_calls![0]!.function.arguments)).toEqual({
            query: "workspace",
          });
        }
      }
    } finally {
      fs.rmSync(dir, { recursive: true, force: true });
    }
  });
});
