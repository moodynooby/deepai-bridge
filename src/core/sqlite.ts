import fs from "node:fs";
import path from "node:path";
import { DatabaseSync } from "node:sqlite";

export interface ThreadEntry {
  thread_id: string;
  title: string;
  model: string;
  created_at: string;
  updated_at: string;
  deleted_at: string | null;
  msg_count: number;
}

function stateDbPath(baseDir: string): string {
  return path.join(baseDir, "userdata", "statev2.sqlite");
}

export function listThreads(baseDir: string): ThreadEntry[] {
  const dbPath = stateDbPath(baseDir);
  if (!fs.existsSync(dbPath)) return [];
  const db = new DatabaseSync(dbPath, { readOnly: true });
  try {
    const tbl = db
      .prepare(
        "SELECT 1 FROM sqlite_master WHERE type='table' AND name='orchestration_v2_projection_threads'",
      )
      .get();
    if (!tbl) return [];

    const rows = db
      .prepare(`
        SELECT t.thread_id, t.title, t.created_at, t.updated_at, t.deleted_at, t.payload_json,
               (SELECT COUNT(*) FROM orchestration_v2_projection_messages m WHERE m.thread_id = t.thread_id) AS msg_count
        FROM orchestration_v2_projection_threads t
        ORDER BY COALESCE(t.deleted_at, t.updated_at, t.created_at) DESC
      `)
      .all() as Array<{
      thread_id: string | null;
      title: string | null;
      created_at: string | null;
      updated_at: string | null;
      deleted_at: string | null;
      payload_json: string | null;
      msg_count: number | null;
    }>;

    return rows.map((r) => {
      let model = "";
      try {
        const p = JSON.parse(r.payload_json || "{}") as {
          modelSelection?: { model?: string };
        };
        model = p.modelSelection?.model ?? "";
      } catch {
        // ignore bad payload json
      }
      return {
        thread_id: r.thread_id ?? "",
        title: r.title || "(untitled)",
        model,
        created_at: r.created_at ?? "",
        updated_at: r.updated_at ?? "",
        deleted_at: r.deleted_at ?? null,
        msg_count: Number(r.msg_count ?? 0),
      };
    });
  } finally {
    db.close();
  }
}

export function setThreadDeleted(baseDir: string, threadId: string, deleted: boolean): string {
  const tid = threadId.trim();
  if (!tid) throw new Error("Missing thread_id");
  const dbPath = stateDbPath(baseDir);
  if (!fs.existsSync(dbPath)) {
    throw new Error("statev2.sqlite not found for this profile");
  }
  const db = new DatabaseSync(dbPath);
  try {
    const row = db
      .prepare("SELECT title, payload_json FROM orchestration_v2_projection_threads WHERE thread_id = ?")
      .get(tid) as { title?: string; payload_json?: string } | undefined;
    if (!row) throw new Error(`Thread not found: ${tid}`);

    const payload = JSON.parse(row.payload_json || "{}") as Record<string, unknown>;
    const title = row.title || "(untitled)";
    if (deleted) {
      const ts = new Date().toISOString();
      payload.deletedAt = ts;
      db.prepare(
        "UPDATE orchestration_v2_projection_threads SET deleted_at = ?, payload_json = ? WHERE thread_id = ?",
      ).run(ts, JSON.stringify(payload), tid);
      return `Deleted '${title}' (${tid.slice(0, 8)}) — restart DeepAI Code to refresh sidebar`;
    } else {
      payload.deletedAt = null;
      db.prepare(
        "UPDATE orchestration_v2_projection_threads SET deleted_at = NULL, payload_json = ? WHERE thread_id = ?",
      ).run(JSON.stringify(payload), tid);
      return `Restored '${title}' (${tid.slice(0, 8)}) — restart DeepAI Code to refresh sidebar`;
    }
  } finally {
    db.close();
  }
}
