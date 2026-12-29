import { describe, expect, test } from "bun:test";
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { DatabaseSync } from "node:sqlite";
import { applyConfigPatch, loadConfig } from "../src/core/config.ts";
import {
  buildUsage,
  formatOpenAIMessages,
  IncrementalToolCallParser,
  parseToolCalls,
} from "../src/core/formatting.ts";
import {
  classifyError,
  errorClassToHttpStatus,
  HealthStore,
} from "../src/core/health.ts";
import { Journal } from "../src/core/journal.ts";
import { loadUnionModels, resolveModelAlias } from "../src/core/models.ts";
import { StreamTrace } from "../src/server/shared.ts";
import {
  ensureProfileMachineId,
  isolatedMachineCommand,
  profileMachineIdHash,
  type Profile,
} from "../src/core/profiles.ts";
import { listThreads, setThreadDeleted } from "../src/core/sqlite.ts";

function makeTempDir(prefix: string): string {
  return fs.mkdtempSync(path.join(os.tmpdir(), prefix));
}

describe("StreamTrace", () => {
  test("records timing and error metadata without retaining streamed text", () => {
    const trace = new StreamTrace();
    trace.record({ type: "delta", text: "private response text" });
    trace.record({ type: "error", error: "socket closed" });

    const snapshot = trace.snapshot();
    expect(snapshot.events).toHaveLength(2);
    expect(snapshot.events[0]).toMatchObject({ type: "delta", text_chars: 21 });
    expect(snapshot.events[1]).toMatchObject({ type: "error", error: "socket closed" });
    expect(JSON.stringify(snapshot)).not.toContain("private response text");
  });
});

describe("IncrementalToolCallParser", () => {
  test("streams prose immediately and emits structured tool call split across chunks", () => {
    const parser = new IncrementalToolCallParser();
    const e1 = parser.push("Let me check. <tool_");
    expect(e1).toEqual([{ type: "text", text: "Let me check. " }]);

    const e2 = parser.push('call>{"name":"read_file","arguments":{"path":"/tmp/a.txt"}}</tool_call> Done.');
    expect(e2.length).toBe(2);
    expect(e2[0]!.type).toBe("tool_call");
    if (e2[0]!.type === "tool_call") {
      expect(e2[0]!.call.function.name).toBe("read_file");
      expect(JSON.parse(e2[0]!.call.function.arguments)).toEqual({ path: "/tmp/a.txt" });
    }
    expect(e2[1]).toEqual({ type: "text", text: " Done." });
    expect(parser.flush()).toEqual([]);
  });

  test("handles nested JSON objects and multiple tool calls", () => {
    const raw =
      'A <tool_call>{"name":"fn1","arguments":{"nested":{"x":1}}}</tool_call> B <tool_call>{"name":"fn2","arguments":{}}</tool_call>';
    const { calls, cleaned } = parseToolCalls(raw);
    expect(calls.length).toBe(2);
    expect(calls[0]!.function.name).toBe("fn1");
    expect(JSON.parse(calls[0]!.function.arguments)).toEqual({ nested: { x: 1 } });
    expect(calls[1]!.function.name).toBe("fn2");
    expect(cleaned).toBe("A  B");
  });

  test("preserves invalid tool_call JSON as text", () => {
    const raw = "Hi <tool_call>{bad json}</tool_call>!";
    const { calls, cleaned } = parseToolCalls(raw);
    expect(calls.length).toBe(0);
    expect(cleaned).toContain("<tool_call>{bad json}</tool_call>");
  });
});

describe("formatOpenAIMessages", () => {
  test("gives concise function-call guidance without local-tool harness wording", () => {
    const out = formatOpenAIMessages(
      [{ role: "user", content: "Check the project." }],
      {
        tools: [{ type: "function", function: { name: "lookup", description: "Lookup", parameters: {} } }],
      },
    );

    expect(out.text).toContain("Call a function by emitting this block:");
    expect(out.text).toContain('<tool_call>{"name":"FUNCTION_NAME","arguments":{...}}</tool_call>');
    expect(out.text).toContain("Functions:");
    expect(out.text).not.toContain("OpenAI-compatible API");
    expect(out.text).not.toContain("local tools");
    expect(out.text).not.toContain("caller's tools");
  });

  test("extracts base64 image attachments and formats tool_choice + response_format", () => {
    const out = formatOpenAIMessages(
      [
        {
          role: "user",
          content: [
            { type: "text", text: "What is this?" },
            { type: "image_url", image_url: { url: "data:image/png;base64,iVBORw0KGgo=" } },
          ],
        },
      ],
      {
        tools: [{ type: "function", function: { name: "lookup", description: "Lookup", parameters: {} } }],
        toolChoice: { type: "function", function: { name: "lookup" } },
        responseFormat: { type: "json_object" },
      },
    );
    expect(out.attachments.length).toBe(1);
    expect(out.attachments[0]!.type).toBe("image");
    expect(out.attachments[0]!.mimeType).toBe("image/png");
    expect(out.text).toContain("Required function: lookup.");
    expect(out.text).toContain("valid JSON object");
    expect(out.toolNames).toEqual(["lookup"]);
  });

  test("buildUsage estimates prompt, completion, and reasoning tokens", () => {
    const u = buildUsage("hello world", "answer here", "thinking...");
    expect(u.prompt_tokens).toBeGreaterThan(0);
    expect(u.completion_tokens).toBeGreaterThan(0);
    expect(u.total_tokens).toBe(u.prompt_tokens + u.completion_tokens);
  });
});

describe("HealthStore & error classification", () => {
  test("classifies errors to proper HTTP statuses", () => {
    expect(classifyError("Quota exceeded 429")).toBe("quota");
    expect(errorClassToHttpStatus("quota")).toBe(429);
    expect(classifyError("model_not_found")).toBe("model_missing");
    expect(errorClassToHttpStatus("model_missing")).toBe(404);
    expect(classifyError("context length exceeded")).toBe("context_exceeded");
    expect(errorClassToHttpStatus("context_exceeded")).toBe(400);
    expect(classifyError("503 overloaded")).toBe("overload");
    expect(errorClassToHttpStatus("overload")).toBe(503);
    expect(classifyError("unauthorized 401")).toBe("auth");
    expect(errorClassToHttpStatus("auth")).toBe(401);
  });

  test("supports concurrency > 1 and clears model_deny on clearMark", () => {
    const dir = makeTempDir("deepai-health-");
    try {
      const cfg = loadConfig();
      cfg.stateFile = path.join(dir, "state.json");
      cfg.maxConcurrencyPerProfile = 2;
      const store = new HealthStore(cfg);

      const r1 = store.tryAcquire("p1");
      const r2 = store.tryAcquire("p1");
      const r3 = store.tryAcquire("p1");
      expect(r1).not.toBeNull();
      expect(r2).not.toBeNull();
      expect(r3).toBeNull();
      r1!();
      expect(store.tryAcquire("p1")).not.toBeNull();

      store.markModelDenied("p1", "foo-model");
      expect(store.isModelDenied("p1", "foo-model")).toBe(true);
      store.clearMark("p1");
      expect(store.isModelDenied("p1", "foo-model")).toBe(false);
    } finally {
      fs.rmSync(dir, { recursive: true, force: true });
    }
  });
});

describe("Models union & aliases", () => {
  test("unions models across multiple profiles and resolves aliases", () => {
    const dir = makeTempDir("deepai-models-");
    try {
      const p1 = path.join(dir, "p1");
      const p2 = path.join(dir, "p2");
      fs.mkdirSync(path.join(p1, "userdata/deepai/pi/deepai"), { recursive: true });
      fs.mkdirSync(path.join(p2, "userdata/deepai/pi/deepai"), { recursive: true });
      fs.writeFileSync(
        path.join(p1, "userdata/deepai/pi/deepai/models.json"),
        JSON.stringify({ providers: { deepai: { models: [{ id: "m-a", contextWindow: 100000 }] } } }),
      );
      fs.writeFileSync(
        path.join(p2, "userdata/deepai/pi/deepai/models.json"),
        JSON.stringify({
          providers: { deepai: { models: [{ id: "m-a", contextWindow: 200000 }, { id: "m-b" }] } },
        }),
      );

      const cfg = loadConfig();
      applyConfigPatch(cfg, { modelAliases: { "gpt-4o": "m-b" } });
      expect(resolveModelAlias(cfg, "gpt-4o")).toBe("m-b");

      const { models, availability } = loadUnionModels(cfg, [
        { label: "p1", baseDir: p1, port: 3773, wsUrl: "ws://127.0.0.1:3773/ws" },
        { label: "p2", baseDir: p2, port: 3774, wsUrl: "ws://127.0.0.1:3774/ws" },
      ]);
      expect(availability.p1).toEqual(["m-a"]);
      expect(availability.p2).toEqual(["m-a", "m-b"]);
      const ma = models.find((m) => m.id === "m-a");
      expect(ma?.profiles).toEqual(["p1", "p2"]);
      expect(ma?.context_length).toBe(200000);
      expect(models.some((m) => m.id === "gpt-4o" && m.alias_for === "m-b")).toBe(true);
    } finally {
      fs.rmSync(dir, { recursive: true, force: true });
    }
  });
});

describe("Per-profile machine id isolation", () => {
  test("generates stable distinct 32-hex ids and exposes the hashed identity", () => {
    const dir = makeTempDir("deepai-machine-id-");
    try {
      const mk = (name: string): Profile => ({
        label: name,
        baseDir: path.join(dir, name),
        port: 3774,
        wsUrl: "ws://127.0.0.1:3774/ws",
      });
      const p1 = mk("a1");
      const p2 = mk("a2");
      const id1 = ensureProfileMachineId(p1);
      const id2 = ensureProfileMachineId(p2);
      expect(id1).toMatch(/^[0-9a-f]{32}$/);
      expect(id2).toMatch(/^[0-9a-f]{32}$/);
      expect(id1).not.toBe(id2);
      expect(ensureProfileMachineId(p1)).toBe(id1);
      expect(profileMachineIdHash(p1.baseDir)).toBe(
        createHash("sha256").update(id1).digest("hex"),
      );
      expect(profileMachineIdHash(path.join(dir, "missing"))).toBe("");

      // Invalid or all-zero files are replaced
      const badPath = path.join(p2.baseDir, ".machine-id");
      fs.writeFileSync(badPath, "00000000000000000000000000000000\n");
      expect(ensureProfileMachineId(p2)).not.toBe("0".repeat(32));
    } finally {
      fs.rmSync(dir, { recursive: true, force: true });
    }
  });

  test("isolated command shows the profile machine id without changing the host", () => {
    const dir = makeTempDir("deepai-machine-ns-");
    try {
      const profile: Profile = {
        label: "ns",
        baseDir: dir,
        port: 3774,
        wsUrl: "ws://127.0.0.1:3774/ws",
      };
      const id = ensureProfileMachineId(profile);
      const hostId = fs.readFileSync("/etc/machine-id", "utf8").trim().toLowerCase();
      expect(id).not.toBe(hostId);

      const isolated = isolatedMachineCommand(
        "/bin/cat",
        ["/etc/machine-id"],
        path.join(dir, ".machine-id"),
      );
      const childId = execFileSync(isolated.command, isolated.args, { encoding: "utf8" })
        .trim()
        .toLowerCase();
      expect(childId).toBe(id);
      expect(fs.readFileSync("/etc/machine-id", "utf8").trim().toLowerCase()).toBe(hostId);
    } finally {
      fs.rmSync(dir, { recursive: true, force: true });
    }
  });
});

describe("Journal tail & native SQLite", () => {
  test("tail reads last N entries and notifies live subscribers", () => {
    const dir = makeTempDir("deepai-journal-");
    try {
      const cfg = loadConfig();
      cfg.logFile = path.join(dir, "test.jsonl");
      const j = new Journal(cfg);
      const seen: number[] = [];
      const unsub = j.subscribe((e) => seen.push(Number(e.seq)));
      for (let i = 1; i <= 5; i += 1) j.write({ seq: i });
      unsub();
      j.write({ seq: 6 });

      expect(seen).toEqual([1, 2, 3, 4, 5]);
      const tailed = j.tail(3);
      expect(tailed.map((e) => e.seq)).toEqual([6, 5, 4]);
      expect(fs.statSync(cfg.logFile).mode & 0o777).toBe(0o600);
    } finally {
      fs.rmSync(dir, { recursive: true, force: true });
    }
  });

  test("listThreads and setThreadDeleted work via native node:sqlite", () => {
    const dir = makeTempDir("deepai-sqlite-");
    try {
      const dbDir = path.join(dir, "userdata");
      fs.mkdirSync(dbDir, { recursive: true });
      const db = new DatabaseSync(path.join(dbDir, "statev2.sqlite"));
      db.exec(`
        CREATE TABLE orchestration_v2_projection_threads (
          thread_id TEXT PRIMARY KEY,
          title TEXT,
          created_at TEXT,
          updated_at TEXT,
          deleted_at TEXT,
          payload_json TEXT
        );
        CREATE TABLE orchestration_v2_projection_messages (
          id TEXT PRIMARY KEY,
          thread_id TEXT
        );
      `);
      db.prepare(
        "INSERT INTO orchestration_v2_projection_threads VALUES (?, ?, ?, ?, ?, ?)",
      ).run("t1", "Hello", "2026-01-01T00:00:00Z", "2026-01-01T00:00:00Z", null, JSON.stringify({ modelSelection: { model: "deepai/m1" } }));
      db.prepare("INSERT INTO orchestration_v2_projection_messages VALUES (?, ?)").run("m1", "t1");
      db.close();

      const before = listThreads(dir);
      expect(before.length).toBe(1);
      expect(before[0]!.msg_count).toBe(1);
      expect(before[0]!.model).toBe("deepai/m1");
      expect(before[0]!.deleted_at).toBeNull();

      setThreadDeleted(dir, "t1", true);
      expect(listThreads(dir)[0]!.deleted_at).not.toBeNull();

      setThreadDeleted(dir, "t1", false);
      expect(listThreads(dir)[0]!.deleted_at).toBeNull();
    } finally {
      fs.rmSync(dir, { recursive: true, force: true });
    }
  });
});
