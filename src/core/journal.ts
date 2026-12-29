import fs from "node:fs";
import path from "node:path";
import type { RuntimeConfig } from "./config.ts";

const LOG_ROTATE_BYTES = 10 * 1024 * 1024;
const TAIL_CHUNK_BYTES = 256 * 1024;

export interface JournalEntry {
  ts: number;
  [key: string]: unknown;
}

export class Journal {
  cfg: RuntimeConfig;
  subscribers: Set<(entry: JournalEntry) => void>;

  constructor(cfg: RuntimeConfig) {
    this.cfg = cfg;
    this.subscribers = new Set();
  }

  write(entry: Record<string, unknown>): void {
    const full: JournalEntry = {
      ts: Math.floor(Date.now() / 1000),
      ...entry,
    };
    for (const cb of this.subscribers) {
      try {
        cb(full);
      } catch {
        // ignore bad subscriber
      }
    }
    if (!this.cfg.loggingEnabled) return;
    try {
      fs.mkdirSync(path.dirname(this.cfg.logFile), { recursive: true });
      this.rotateIfNeeded();
      fs.appendFileSync(this.cfg.logFile, `${JSON.stringify(full)}\n`, {
        encoding: "utf8",
        mode: 0o600,
      });
      fs.chmodSync(this.cfg.logFile, 0o600);
      const rotatedFile = `${this.cfg.logFile}.1`;
      if (fs.existsSync(rotatedFile)) fs.chmodSync(rotatedFile, 0o600);
    } catch {
      // best effort
    }
  }

  rotateIfNeeded(): void {
    try {
      const stat = fs.statSync(this.cfg.logFile);
      if (stat.size >= LOG_ROTATE_BYTES) {
        fs.chmodSync(this.cfg.logFile, 0o600);
        const rotatedFile = `${this.cfg.logFile}.1`;
        fs.renameSync(this.cfg.logFile, rotatedFile);
        fs.chmodSync(rotatedFile, 0o600);
      }
    } catch {
      // file does not exist yet
    }
  }

  /** Reads only the tail of the JSONL file from EOF instead of loading all 10 MB. */
  tail(limit = 200): JournalEntry[] {
    if (!fs.existsSync(this.cfg.logFile)) return [];
    let fd: number | null = null;
    try {
      fd = fs.openSync(this.cfg.logFile, "r");
      const size = fs.fstatSync(fd).size;
      if (size === 0) return [];
      const readLen = Math.min(size, TAIL_CHUNK_BYTES);
      const start = size - readLen;
      const buf = Buffer.allocUnsafe(readLen);
      fs.readSync(fd, buf, 0, readLen, start);
      let text = buf.toString("utf8");
      if (start > 0) {
        const firstNewline = text.indexOf("\n");
        if (firstNewline >= 0) text = text.slice(firstNewline + 1);
      }
      const out: JournalEntry[] = [];
      const lines = text.split("\n");
      for (let i = lines.length - 1; i >= 0 && out.length < limit; i -= 1) {
        const line = lines[i]?.trim();
        if (!line) continue;
        try {
          out.push(JSON.parse(line) as JournalEntry);
        } catch {
          // skip corrupt line
        }
      }
      return out;
    } catch {
      return [];
    } finally {
      if (fd !== null) {
        try {
          fs.closeSync(fd);
        } catch {
          // ignore
        }
      }
    }
  }

  subscribe(cb: (entry: JournalEntry) => void): () => void {
    this.subscribers.add(cb);
    return () => {
      this.subscribers.delete(cb);
    };
  }
}
