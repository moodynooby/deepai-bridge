import { execFile } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { promisify } from "node:util";
import {
  applyConfigPatch,
  redactConfig,
  saveConfigPatch,
  type MutableConfigPatch,
} from "../core/config.ts";
import { loadUnionModels, readProfileModels } from "../core/models.ts";
import {
  createProfile,
  deleteProfile,
  discoverProfiles,
  launchDesktop,
  launchHeadless,
  listSessions,
  pinActiveProfile,
  profileMachineIdHash,
  readActiveProfile,
  stopHeadless,
  tcpAlive,
  unpinActiveProfile,
} from "../core/profiles.ts";
import { listThreads, setThreadDeleted } from "../core/sqlite.ts";
import controlUiHtml from "./control_ui.html" with { type: "text" };
import { jsonResponse, type ServerContext } from "./shared.ts";

const execFileAsync = promisify(execFile);

export async function buildControlState(ctx: ServerContext) {
  const profiles = discoverProfiles(ctx.cfg);
  const pinnedActive = readActiveProfile(ctx.cfg);
  const { models } = loadUnionModels(ctx.cfg, profiles);
  const healthSnap = await ctx.pool.probeHealth(models.length);

  const accounts_by_label: Record<string, Record<string, unknown>> = {};
  for (const item of healthSnap.profiles) {
    const label = String(item.label ?? "");
    const rawAcct = item.account as Record<string, unknown> | null | undefined;
    const acct = rawAcct ?? {};
    const st = (acct.status as Record<string, unknown> | undefined) ?? {};
    const al = (st.allowance as Record<string, unknown> | undefined) ?? {};
    const hs = (acct.historySync as Record<string, unknown> | undefined) ?? {};
    accounts_by_label[label] = {
      has_account: Boolean(rawAcct),
      signed_in: Boolean(st.signedIn),
      username: String(st.username ?? ""),
      account_id: String(st.accountId ?? ""),
      is_pro: Boolean(st.isPro),
      plan: String(st.plan ?? ""),
      balance: String(al.balance ?? "0"),
      granted: String(al.granted ?? "0"),
      refresh_at: String(al.refreshAt ?? ""),
      allowance_enabled: Boolean(al.enabled),
      allowance_stale: Boolean(st.allowanceStale),
      cloud_sync: Boolean(st.cloudSyncEnabled),
      analytics: Boolean(st.analyticsEnabled),
      history_pending: Number(hs.pending ?? 0),
      history_quarantined: Number(hs.quarantined ?? 0),
      history_warning: String(hs.warning ?? ""),
      health_state: String(item.health_state ?? ""),
      health_until: String(item.health_until ?? ""),
      health_strikes: Number(item.health_strikes ?? 0),
      in_flight: Boolean(item.in_flight),
      in_flight_count: Number(item.in_flight_count ?? 0),
      ws_connected: Boolean(item.ws_connected),
      last_ok: Number(item.last_ok ?? 0),
      last_error: String(item.last_error ?? ""),
    };
  }

  const profileEntries = await Promise.all(
    profiles.map(async (p) => ({
      label: p.label,
      base_dir: p.baseDir,
      port: p.port,
      port_live: await tcpAlive(p.port),
      model_count: readProfileModels(p.baseDir).length,
      machine_id_hash: profileMachineIdHash(p.baseDir),
    })),
  );

  const autoFirst =
    profileEntries.find((p) => Boolean(accounts_by_label[p.label]?.ws_connected)) ??
    profileEntries.find((p) => p.port_live) ??
    profileEntries[0];

  const active = pinnedActive ?? (autoFirst
    ? {
        label: autoFirst.label,
        base_dir: autoFirst.base_dir,
        port: autoFirst.port,
      }
    : {
        label: "default",
        base_dir: ctx.cfg.defaultBaseDir,
        port: 3773,
      });

  return {
    active,
    pinned: Boolean(pinnedActive),
    health: {
      service_active: true,
      http_ok: healthSnap.ok,
      ws_connected: healthSnap.ws_connected,
      models_count: healthSnap.models_count,
      mode: healthSnap.mode,
      strict_tools: healthSnap.strict_tools,
      error: healthSnap.error ?? "",
      denied_models: healthSnap.denied_models,
      accounts_by_label,
    },
    profiles: profileEntries,
  };
}

export async function handleControlRequest(
  ctx: ServerContext,
  req: Request,
  pathname: string,
): Promise<Response | null> {
  const method = req.method;
  const cors = ctx.cfg.corsOrigin;

  if (pathname === "/" && method === "GET") {
    return new Response(controlUiHtml, {
      status: 200,
      headers: { "Content-Type": "text/html; charset=utf-8" },
    });
  }

  if (pathname === "/api/state" && method === "GET") {
    return jsonResponse(await buildControlState(ctx), 200, cors);
  }

  if (pathname === "/api/config" && method === "GET") {
    return jsonResponse(redactConfig(ctx.cfg), 200, cors);
  }

  if ((pathname === "/api/config" && (method === "PATCH" || method === "POST" || method === "PUT"))) {
    try {
      const patch = (await req.json()) as MutableConfigPatch;
      applyConfigPatch(ctx.cfg, patch);
      saveConfigPatch(ctx.cfg);
      ctx.pool.invalidateHealthCache();
      return jsonResponse(
        { message: "Config updated (hot-reloaded, no restart needed)", config: redactConfig(ctx.cfg) },
        200,
        cors,
      );
    } catch (err) {
      return jsonResponse({ error: String(err) }, 400, cors);
    }
  }

  if (pathname === "/api/journal" && method === "GET") {
    return jsonResponse({ path: ctx.cfg.logFile, entries: ctx.journal.tail(200) }, 200, cors);
  }

  if (pathname === "/api/events" && method === "GET") {
    // Live SSE push for journal events (replaces 4s polling).
    const encoder = new TextEncoder();
    let unsubscribe = () => {};
    let pingTimer: ReturnType<typeof setInterval> | null = null;
    const readable = new ReadableStream<Uint8Array>({
      start(controller) {
        controller.enqueue(encoder.encode(": connected\n\n"));
        unsubscribe = ctx.journal.subscribe((entry) => {
          try {
            controller.enqueue(encoder.encode(`event: journal\ndata: ${JSON.stringify(entry)}\n\n`));
          } catch {
            // closed
          }
        });
        pingTimer = setInterval(() => {
          try {
            controller.enqueue(encoder.encode(": ping\n\n"));
          } catch {
            // closed
          }
        }, 15_000);
      },
      cancel() {
        unsubscribe();
        if (pingTimer) clearInterval(pingTimer);
      },
    });
    return new Response(readable, {
      status: 200,
      headers: {
        "Content-Type": "text/event-stream; charset=utf-8",
        "Cache-Control": "no-cache",
        Connection: "keep-alive",
        "Access-Control-Allow-Origin": cors,
      },
    });
  }

  if (pathname === "/api/models" && method === "GET") {
    const profiles = discoverProfiles(ctx.cfg);
    const { models, availability } = loadUnionModels(ctx.cfg, profiles);
    return jsonResponse(
      {
        source: "union",
        models,
        availability,
        profiles: profiles.map((p) => p.label),
      },
      200,
      cors,
    );
  }

  if (pathname === "/api/logs" && method === "GET") {
    try {
      const { stdout, stderr } = await execFileAsync("journalctl", [
        "--user",
        "-u",
        "deepai-orch-bridge.service",
        "-n",
        "200",
        "--no-pager",
      ]);
      return jsonResponse({ ok: true, output: stdout.trim() ? stdout : stderr.trim() }, 200, cors);
    } catch (err) {
      return jsonResponse({ ok: false, output: String(err) }, 200, cors);
    }
  }

  if (pathname === "/api/profiles/unpin" && method === "POST") {
    const existed = unpinActiveProfile(ctx.cfg);
    ctx.pool.invalidateHealthCache();
    return jsonResponse(
      {
        message: existed
          ? "Unpinned profile — auto failover active immediately (no restart)"
          : "No profile is currently pinned (already using auto order)",
        state: await buildControlState(ctx),
      },
      200,
      cors,
    );
  }

  if (pathname === "/api/profiles" && method === "POST") {
    try {
      const body = (await req.json()) as { name?: string };
      const prof = createProfile(ctx.cfg, body.name ?? "");
      ctx.pool.invalidateHealthCache();
      return jsonResponse(
        {
          message: `Created profile '${prof.label}' on port ${prof.port}`,
          state: await buildControlState(ctx),
        },
        200,
        cors,
      );
    } catch (err) {
      return jsonResponse({ error: err instanceof Error ? err.message : String(err) }, 400, cors);
    }
  }

  if (pathname === "/api/playground" && method === "POST") {
    try {
      const body = (await req.json()) as { model?: string; prompt?: string };
      const prompt = (body.prompt ?? "").trim();
      if (!prompt) return jsonResponse({ error: "Missing prompt" }, 400, cors);
      const model = (body.model ?? ctx.cfg.defaultModel).trim();
      const t0 = Date.now();
      const handle = await ctx.pool.startWithFailover(model, prompt, [], false, req.signal);
      const textAcc: string[] = [];
      const thoughtAcc: string[] = [];
      try {
        if (handle.firstEvent?.type === "delta" && handle.firstEvent.text) textAcc.push(handle.firstEvent.text);
        if (handle.firstEvent?.type === "thought" && handle.firstEvent.text) thoughtAcc.push(handle.firstEvent.text);
        if (handle.firstEvent?.type !== "done" && handle.firstEvent?.type !== "error") {
          for await (const ev of handle.events) {
            if (ev.type === "delta" && ev.text) textAcc.push(ev.text);
            else if (ev.type === "thought" && ev.text) thoughtAcc.push(ev.text);
            else if (ev.type === "done" || ev.type === "error") break;
          }
        }
      } finally {
        handle.release();
      }
      return jsonResponse(
        {
          profile: handle.profile.label,
          model: handle.usedModel,
          ms: Date.now() - t0,
          text: textAcc.join(""),
          reasoning: thoughtAcc.join(""),
          attempts: handle.attempts,
        },
        200,
        cors,
      );
    } catch (err) {
      return jsonResponse({ error: err instanceof Error ? err.message : String(err) }, 502, cors);
    }
  }

  const mBridge = /^\/api\/bridge\/(start|restart|stop)$/.exec(pathname);
  if (mBridge && method === "POST") {
    const action = mBridge[1]!;
    try {
      await execFileAsync("systemctl", ["--user", action, "deepai-orch-bridge.service"]);
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      return jsonResponse(
        { error: `Failed to ${action} deepai-orch-bridge.service: ${msg}` },
        500,
        cors,
      );
    }
    ctx.pool.invalidateHealthCache();
    return jsonResponse(
      { message: `Bridge service: ${action}`, state: await buildControlState(ctx) },
      200,
      cors,
    );
  }

  const mProf = /^\/api\/profiles\/([^/]+)(?:\/(.+))?$/.exec(pathname);
  if (mProf) {
    const label = decodeURIComponent(mProf[1]!);
    const sub = mProf[2] ?? "";
    const prof = discoverProfiles(ctx.cfg).find((p) => p.label === label);

    if (sub === "clear-marks" && method === "POST") {
      const removed = ctx.pool.health.clearMark(label);
      ctx.pool.invalidateHealthCache();
      return jsonResponse(
        {
          message: removed
            ? `Cleared marks for '${label}' immediately (no restart)`
            : `'${label}' has no marks to clear`,
          state: await buildControlState(ctx),
        },
        200,
        cors,
      );
    }

    if (!prof) return jsonResponse({ error: `Unknown profile '${label}'` }, 404, cors);

    if (sub === "" && method === "DELETE") {
      try {
        await deleteProfile(ctx.cfg, prof);
        ctx.pool.invalidateHealthCache();
        return jsonResponse(
          { message: `Deleted profile '${label}'`, state: await buildControlState(ctx) },
          200,
          cors,
        );
      } catch (err) {
        return jsonResponse({ error: err instanceof Error ? err.message : String(err) }, 400, cors);
      }
    }
    if (sub === "activate" && method === "POST") {
      pinActiveProfile(ctx.cfg, prof);
      ctx.pool.invalidateHealthCache();
      return jsonResponse(
        {
          message: `Pinned '${prof.label}' (port ${prof.port}) — active immediately (no restart)`,
          state: await buildControlState(ctx),
        },
        200,
        cors,
      );
    }
    if (sub === "headless/start" && method === "POST") {
      launchHeadless(ctx.cfg, prof);
      ctx.pool.invalidateHealthCache();
      return jsonResponse(
        {
          message: `Started headless server for '${prof.label}' on 127.0.0.1:${prof.port}`,
          state: await buildControlState(ctx),
        },
        200,
        cors,
      );
    }
    if (sub === "headless/stop" && method === "POST") {
      const stopped = await stopHeadless(prof);
      ctx.pool.invalidateHealthCache();
      return jsonResponse(
        {
          message: stopped
            ? `Stopped headless server for '${prof.label}'`
            : `No headless server process matched '${prof.label}'`,
          state: await buildControlState(ctx),
        },
        200,
        cors,
      );
    }
    if (sub === "desktop" && method === "POST") {
      await launchDesktop(prof);
      ctx.pool.invalidateHealthCache();
      return jsonResponse(
        {
          message: `Opened DeepAI Code desktop for '${prof.label}'`,
          state: await buildControlState(ctx),
        },
        200,
        cors,
      );
    }
    if (sub === "sessions" && method === "GET") {
      return jsonResponse({ output: await listSessions(ctx.cfg, prof) }, 200, cors);
    }
    if (sub === "threads" && method === "GET") {
      try {
        return jsonResponse({ threads: listThreads(prof.baseDir) }, 200, cors);
      } catch (err) {
        return jsonResponse({ error: String(err) }, 400, cors);
      }
    }
    const mThread = /^threads\/([^/]+)(\/restore)?$/.exec(sub);
    if (mThread) {
      const tid = decodeURIComponent(mThread[1]!);
      if (mThread[2] === "/restore" && method === "POST") {
        try {
          const message = setThreadDeleted(prof.baseDir, tid, false);
          return jsonResponse({ message, threads: listThreads(prof.baseDir) }, 200, cors);
        } catch (err) {
          return jsonResponse({ error: String(err) }, 400, cors);
        }
      }
      if (!mThread[2] && method === "DELETE") {
        try {
          const message = setThreadDeleted(prof.baseDir, tid, true);
          return jsonResponse({ message, threads: listThreads(prof.baseDir) }, 200, cors);
        } catch (err) {
          return jsonResponse({ error: String(err) }, 400, cors);
        }
      }
    }
  }

  return null;
}
