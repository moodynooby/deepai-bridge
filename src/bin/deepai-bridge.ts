import { loadConfig } from "../core/config.ts";
import { HealthStore } from "../core/health.ts";
import { Journal } from "../core/journal.ts";
import { loadUnionModels, resolveModelAlias } from "../core/models.ts";
import { PoolManager } from "../core/pool.ts";
import { discoverProfiles } from "../core/profiles.ts";
import { handleAnthropicMessages } from "../server/anthropic.ts";
import { handleControlRequest } from "../server/control-api.ts";
import { handleChatCompletions } from "../server/openai.ts";
import { handleResponses } from "../server/responses.ts";
import { jsonResponse, type ServerContext } from "../server/shared.ts";

export function createFetchHandler(ctx: ServerContext) {
  return async (req: Request): Promise<Response> => {
    const url = new URL(req.url);
    const pathname = url.pathname;
    const method = req.method;
    const cors = ctx.cfg.corsOrigin;

    if (method === "OPTIONS") {
      return new Response(null, {
        status: 204,
        headers: {
          "Access-Control-Allow-Origin": cors,
          "Access-Control-Allow-Headers": "Content-Type, Authorization, X-API-Key, anthropic-version",
          "Access-Control-Allow-Methods": "GET, POST, PUT, PATCH, DELETE, OPTIONS",
        },
      });
    }

    // Optional API key guard for inference endpoints when ORCH_BRIDGE_API_KEY is configured.
    if (ctx.cfg.apiKey && pathname.startsWith("/v1/") && pathname !== "/v1/health") {
      const auth = req.headers.get("authorization") ?? "";
      const xKey = req.headers.get("x-api-key") ?? "";
      const bearer = auth.startsWith("Bearer ") ? auth.slice(7).trim() : "";
      if (bearer !== ctx.cfg.apiKey && xKey !== ctx.cfg.apiKey) {
        return jsonResponse(
          { error: { message: "Invalid API key", type: "invalid_api_key" } },
          401,
          cors,
        );
      }
    }

    if ((pathname === "/health" || pathname === "/v1/health") && method === "GET") {
      const force = url.searchParams.get("force") === "1";
      const profiles = discoverProfiles(ctx.cfg);
      const { models } = loadUnionModels(ctx.cfg, profiles);
      const snap = await ctx.pool.probeHealth(models.length, force);
      return jsonResponse(snap, snap.ok ? 200 : 503, cors);
    }

    if (pathname === "/v1/models" && method === "GET") {
      const profiles = discoverProfiles(ctx.cfg);
      const { models } = loadUnionModels(ctx.cfg, profiles);
      return jsonResponse({ object: "list", data: models }, 200, cors);
    }

    if (pathname.startsWith("/v1/models/") && method === "GET") {
      const rawId = decodeURIComponent(pathname.slice("/v1/models/".length));
      const profiles = discoverProfiles(ctx.cfg);
      const { models } = loadUnionModels(ctx.cfg, profiles);
      const resolved = resolveModelAlias(ctx.cfg, rawId);
      const found = models.find((m) => m.id === rawId || m.id === resolved);
      if (found) return jsonResponse(found, 200, cors);
      return jsonResponse({ error: { message: "model_not_found", code: "model_not_found" } }, 404, cors);
    }

    if (pathname === "/v1/chat/completions" && method === "POST") {
      return await handleChatCompletions(ctx, req);
    }

    if (pathname === "/v1/responses" && method === "POST") {
      return await handleResponses(ctx, req);
    }

    if (pathname === "/v1/messages" && method === "POST") {
      return await handleAnthropicMessages(ctx, req);
    }

    const ctrlRes = await handleControlRequest(ctx, req, pathname);
    if (ctrlRes) return ctrlRes;

    ctx.journal.write({
      route: "unhandled",
      method,
      path: pathname,
      status: 404,
    });
    return jsonResponse({ error: { message: "not_found", code: "not_found" } }, 404, cors);
  };
}

if (import.meta.main) {
  const cfg = loadConfig();
  const health = new HealthStore(cfg);
  const journal = new Journal(cfg);
  const pool = new PoolManager(cfg, health, {
    onLog: (msg) => console.log(`[pool] ${msg}`),
  });
  const ctx: ServerContext = { cfg, pool, journal };

  const server = Bun.serve({
    hostname: cfg.bindHost,
    port: cfg.bindPort,
    idleTimeout: 255,
    fetch: createFetchHandler(ctx),
  });

  console.log(`deepai-bridge-ts listening on http://${server.hostname}:${server.port}/`);
  console.log(`  Dashboard UI:     http://${server.hostname}:${server.port}/`);
  console.log(`  OpenAI API:       http://${server.hostname}:${server.port}/v1/chat/completions`);
  console.log(`  Responses API:    http://${server.hostname}:${server.port}/v1/responses`);
  console.log(`  Anthropic API:    http://${server.hostname}:${server.port}/v1/messages`);
  console.log(`  Live SSE Events:  http://${server.hostname}:${server.port}/api/events`);

  const shutdown = async () => {
    server.stop(true);
    await pool.closeAll();
    process.exit(0);
  };
  process.on("SIGINT", () => void shutdown());
  process.on("SIGTERM", () => void shutdown());
}
