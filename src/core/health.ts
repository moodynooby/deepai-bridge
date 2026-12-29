import fs from "node:fs";
import path from "node:path";
import type { RuntimeConfig } from "./config.ts";

export type ErrorClass =
  | "quota"
  | "overload"
  | "session_busy"
  | "model_missing"
  | "context_exceeded"
  | "auth"
  | "error";

export interface HealthRecord {
  state: string;
  until: number;
  strikes: number;
  last_error: string;
  last_ok: number;
}

export function nowEpoch(): number {
  return Math.floor(Date.now() / 1000);
}

export function capStr(s: string, maxChars: number): string {
  return s.length <= maxChars ? s : `${s.slice(0, maxChars)}…[truncated]`;
}

export function classifyError(msg: string): ErrorClass {
  const low = msg.toLowerCase();
  if (
    low.includes("quota") ||
    low.includes("allowance") ||
    low.includes("insufficient") ||
    low.includes("rate limit") ||
    low.includes("429") ||
    low.includes("machine_bound") ||
    low.includes("daily") ||
    low.includes("not available right now")
  ) {
    return "quota";
  }
  if (
    low.includes("overload") ||
    low.includes("503") ||
    low.includes("529") ||
    low.includes("capacity") ||
    low.includes("temporarily unavailable") ||
    low.includes("call_timeout") ||
    low.includes("time limit")
  ) {
    return "overload";
  }
  if (low.includes("session_busy") || low.includes("409") || low.includes("busy")) {
    return "session_busy";
  }
  if (
    low.includes("model_not_found") ||
    low.includes("not available on this endpoint") ||
    low.includes("unknown model")
  ) {
    return "model_missing";
  }
  if (
    low.includes("context") &&
    (low.includes("length") || low.includes("exceed") || low.includes("token"))
  ) {
    return "context_exceeded";
  }
  if (
    low.includes("unauthorized") ||
    low.includes("forbidden") ||
    low.includes("401") ||
    low.includes("auth session")
  ) {
    return "auth";
  }
  return "error";
}

export function errorClassToHttpStatus(cls: ErrorClass): number {
  switch (cls) {
    case "quota":
      return 429;
    case "overload":
    case "session_busy":
      return 503;
    case "model_missing":
      return 404;
    case "context_exceeded":
      return 400;
    case "auth":
      return 401;
    default:
      return 502;
  }
}

export class HealthStore {
  cfg: RuntimeConfig;
  records: Map<string, HealthRecord>;
  modelDeny: Map<string, number>;
  inFlight: Map<string, number>;
  waiters: Set<() => void>;

  constructor(cfg: RuntimeConfig) {
    this.cfg = cfg;
    this.records = new Map();
    this.modelDeny = new Map();
    this.inFlight = new Map();
    this.waiters = new Set();
    this.load();
  }

  load(): void {
    try {
      const raw = fs.readFileSync(this.cfg.stateFile, "utf8");
      const parsed = JSON.parse(raw) as Record<string, Partial<HealthRecord>>;
      for (const [label, r] of Object.entries(parsed)) {
        this.records.set(label, {
          state: r.state ?? "",
          until: typeof r.until === "number" ? r.until : 0,
          strikes: typeof r.strikes === "number" ? r.strikes : 0,
          last_error: r.last_error ?? "",
          last_ok: typeof r.last_ok === "number" ? r.last_ok : 0,
        });
      }
    } catch {
      // ignore missing/corrupt state file
    }
  }

  save(): void {
    const obj: Record<string, HealthRecord> = {};
    for (const [k, v] of this.records.entries()) obj[k] = v;
    try {
      fs.mkdirSync(path.dirname(this.cfg.stateFile), { recursive: true });
      fs.writeFileSync(this.cfg.stateFile, JSON.stringify(obj, null, 2));
    } catch {
      // best effort
    }
  }

  getRecord(label: string): HealthRecord {
    return (
      this.records.get(label) ?? {
        state: "ok",
        until: 0,
        strikes: 0,
        last_error: "",
        last_ok: 0,
      }
    );
  }

  isMarked(label: string): boolean {
    const rec = this.records.get(label);
    if (!rec) return false;
    return Boolean(rec.state && rec.state !== "ok" && rec.until > nowEpoch());
  }

  clearMark(label: string): boolean {
    const existed = this.records.delete(label);
    for (const key of this.modelDeny.keys()) {
      if (key.startsWith(`${label}::`)) this.modelDeny.delete(key);
    }
    if (existed) this.save();
    return existed;
  }

  markOk(label: string): void {
    const prev = this.getRecord(label);
    const changed = Boolean(prev.state && prev.state !== "ok");
    this.records.set(label, {
      state: "ok",
      until: 0,
      strikes: 0,
      last_error: "",
      last_ok: nowEpoch(),
    });
    if (changed) this.save();
  }

  markFailure(label: string, cls: ErrorClass, err: string): void {
    const now = nowEpoch();
    const rec = { ...this.getRecord(label) };
    rec.strikes += 1;
    rec.last_error = capStr(err, 256);
    if (cls === "quota") {
      rec.state = "quota";
      rec.until = now + Math.max(60, this.cfg.quotaMinSeconds);
      this.records.set(label, rec);
      this.save();
    } else if (cls === "overload") {
      rec.state = "overload";
      const secs =
        rec.strikes <= 1 ? this.cfg.overloadFirstSeconds : this.cfg.overloadRepeatSeconds;
      rec.until = now + Math.max(60, secs);
      this.records.set(label, rec);
      this.save();
    } else {
      this.records.set(label, rec);
    }
  }

  isModelDenied(label: string, model: string): boolean {
    const key = `${label}::${model}`;
    const until = this.modelDeny.get(key);
    if (until === undefined) return false;
    if (until > nowEpoch()) return true;
    this.modelDeny.delete(key);
    return false;
  }

  markModelDenied(label: string, model: string): void {
    if (this.cfg.modelDenySeconds <= 0) return;
    this.modelDeny.set(`${label}::${model}`, nowEpoch() + this.cfg.modelDenySeconds);
  }

  deniedModelsSnapshot(): Array<{ label: string; model: string; until: number }> {
    const now = nowEpoch();
    const out: Array<{ label: string; model: string; until: number }> = [];
    for (const [key, until] of this.modelDeny.entries()) {
      if (until <= now) {
        this.modelDeny.delete(key);
        continue;
      }
      const sep = key.indexOf("::");
      if (sep > 0) {
        out.push({ label: key.slice(0, sep), model: key.slice(sep + 2), until });
      }
    }
    return out;
  }

  inFlightCount(label: string): number {
    return this.inFlight.get(label) ?? 0;
  }

  tryAcquire(label: string): (() => void) | null {
    const cur = this.inFlight.get(label) ?? 0;
    if (cur >= this.cfg.maxConcurrencyPerProfile) return null;
    this.inFlight.set(label, cur + 1);
    let released = false;
    return () => {
      if (released) return;
      released = true;
      const next = (this.inFlight.get(label) ?? 1) - 1;
      if (next <= 0) this.inFlight.delete(label);
      else this.inFlight.set(label, next);
      for (const wake of this.waiters) wake();
      this.waiters.clear();
    };
  }

  waitForRelease(timeoutMs: number): Promise<void> {
    return new Promise((resolve) => {
      let done = false;
      const finish = () => {
        if (done) return;
        done = true;
        clearTimeout(timer);
        this.waiters.delete(finish);
        resolve();
      };
      const timer = setTimeout(finish, timeoutMs);
      this.waiters.add(finish);
    });
  }
}
