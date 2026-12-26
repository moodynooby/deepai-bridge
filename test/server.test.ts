import { describe, expect, test } from "bun:test";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { createFetchHandler } from "../src/bin/deepai-bridge.ts";
import { loadConfig } from "../src/core/config.ts";
import { HealthStore } from "../src/core/health.ts";
import { Journal } from "../src/core/journal.ts";
import { PoolManager } from "../src/core/pool.ts";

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
          }),
        }),
      );
      expect(patch.status).toBe(200);
      expect(ctx.cfg.maxConcurrencyPerProfile).toBe(4);
      expect(ctx.cfg.modelAliases["my-alias"]).toBe("deepseek-v4.1-flash");

      const modelsRes = await handler(new Request("http://127.0.0.1/v1/models"));
      const modelsJson = (await modelsRes.json()) as { data: Array<{ id: string }> };
      expect(modelsJson.data.some((m) => m.id === "my-alias")).toBe(true);
    } finally {
      fs.rmSync(dir, { recursive: true, force: true });
    }
  });
});
