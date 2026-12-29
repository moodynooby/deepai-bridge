import fs from "node:fs";
import os from "node:os";
import path from "node:path";

export interface RuntimeConfig {
  bindHost: string;
  bindPort: number;
  uiPort: number;
  apiKey: string;
  deepaiBin: string;
  cacheDir: string;
  accountsDir: string;
  defaultBaseDir: string;
  stateFile: string;
  activeFile: string;
  logFile: string;
  configFile: string;
  defaultModel: string;
  fallbackModel: string;
  runtimeMode: string;
  acpRuntimeMode: string;
  quotaMinSeconds: number;
  overloadFirstSeconds: number;
  overloadRepeatSeconds: number;
  modelDenySeconds: number;
  queueTimeoutSeconds: number;
  rpcTimeoutMs: number;
  turnTimeoutMs: number;
  healthCacheTtlMs: number;
  maxConcurrencyPerProfile: number;
  strictTools: boolean;
  logBodies: boolean;
  logStreamEvents: boolean;
  loggingEnabled: boolean;
  modelAliases: Record<string, string>;
  blockedModels: string[];
  corsOrigin: string;
}

export interface MutableConfigPatch {
  defaultModel?: string;
  fallbackModel?: string;
  runtimeMode?: string;
  quotaMinSeconds?: number;
  overloadFirstSeconds?: number;
  overloadRepeatSeconds?: number;
  modelDenySeconds?: number;
  queueTimeoutSeconds?: number;
  maxConcurrencyPerProfile?: number;
  strictTools?: boolean;
  logBodies?: boolean;
  logStreamEvents?: boolean;
  modelAliases?: Record<string, string>;
  blockedModels?: string[];
  corsOrigin?: string;
}

function envStr(key: string, fallback: string): string {
  const val = process.env[key];
  return val !== undefined && val.trim() !== "" ? val.trim() : fallback;
}

function envInt(key: string, fallback: number): number {
  const raw = process.env[key];
  if (raw === undefined || raw.trim() === "") return fallback;
  const n = Number.parseInt(raw.trim(), 10);
  return Number.isFinite(n) ? n : fallback;
}

export function homeDir(): string {
  return process.env.HOME || os.homedir() || "/tmp";
}

function parseAliasesEnv(): Record<string, string> {
  const raw = process.env.DEEPAI_MODEL_ALIASES;
  if (!raw) return {};
  try {
    const parsed = JSON.parse(raw);
    if (parsed && typeof parsed === "object" && !Array.isArray(parsed)) {
      const out: Record<string, string> = {};
      for (const [k, v] of Object.entries(parsed)) {
        if (typeof v === "string" && k.trim() && v.trim()) {
          out[k.trim()] = v.trim();
        }
      }
      return out;
    }
  } catch {
    // support comma-separated k=v pairs
    const out: Record<string, string> = {};
    for (const pair of raw.split(",")) {
      const idx = pair.indexOf("=");
      if (idx > 0) {
        const k = pair.slice(0, idx).trim();
        const v = pair.slice(idx + 1).trim();
        if (k && v) out[k] = v;
      }
    }
    return out;
  }
  return {};
}

export function loadConfig(): RuntimeConfig {
  const home = homeDir();
  const bindPort = envInt("ORCH_BRIDGE_PORT", 8899);
  const cacheDir = envStr("DEEPAI_CACHE_DIR", path.join(home, ".cache", "deepai-transport"));
  const configFile = envStr("ORCH_BRIDGE_CONFIG_FILE", path.join(cacheDir, "bridge-config.json"));

  const base: RuntimeConfig = {
    bindHost: envStr("ORCH_BRIDGE_HOST", "127.0.0.1"),
    bindPort,
    uiPort: envInt("DEEPAI_UI_PORT", 8898),
    apiKey: envStr("ORCH_BRIDGE_API_KEY", ""),
    deepaiBin: envStr("DEEPAI_BIN", path.join(home, ".deepai-code", "bin", "deepai")),
    cacheDir,
    accountsDir: envStr("DEEPAI_ACCOUNTS_DIR", path.join(home, ".local", "share", "deepai-accounts")),
    defaultBaseDir: envStr("DEEPAI_DEFAULT_BASE_DIR", path.join(home, ".deepai-code")),
    stateFile: envStr("ORCH_BRIDGE_STATE_FILE", path.join(cacheDir, "orch-bridge-state.json")),
    activeFile: envStr("DEEPAI_ACTIVE_FILE", path.join(cacheDir, "active-account.json")),
    logFile: envStr("ORCH_BRIDGE_LOG_FILE", path.join(cacheDir, `orch-bridge-${bindPort}.jsonl`)),
    configFile,
    defaultModel: envStr("DEEPAI_DEFAULT_MODEL", "nemotron-3.5-lightning-free"),
    fallbackModel: envStr("DEEPAI_FALLBACK_MODEL", ""),
    runtimeMode: envStr("DEEPAI_ORCH_RUNTIME_MODE", "full-access"),
    acpRuntimeMode: envStr("DEEPAI_ACP_RUNTIME_MODE", "full-access"),
    quotaMinSeconds: envInt("DEEPAI_QUOTA_MIN_SECONDS", 86_400),
    overloadFirstSeconds: envInt("DEEPAI_OVERLOAD_FIRST_SECONDS", 43_200),
    overloadRepeatSeconds: envInt("DEEPAI_OVERLOAD_REPEAT_SECONDS", 21_600),
    modelDenySeconds: envInt("DEEPAI_MODEL_DENY_SECONDS", 3_600),
    queueTimeoutSeconds: envInt("DEEPAI_QUEUE_TIMEOUT_SECONDS", 300),
    rpcTimeoutMs: envInt("DEEPAI_RPC_TIMEOUT_MS", 30_000),
    turnTimeoutMs: envInt("DEEPAI_TURN_TIMEOUT_MS", 180_000),
    healthCacheTtlMs: envInt("DEEPAI_HEALTH_CACHE_TTL_MS", 5_000),
    maxConcurrencyPerProfile: Math.max(1, envInt("DEEPAI_MAX_CONCURRENCY", 1)),
    strictTools: process.env.BRIDGE_STRICT_TOOLS === "1",
    logBodies: process.env.BRIDGE_LOG_BODIES === "1",
    logStreamEvents: process.env.BRIDGE_LOG_STREAM_EVENTS === "1",
    loggingEnabled: process.env.BRIDGE_LOG !== "0",
    modelAliases: parseAliasesEnv(),
    blockedModels: envStr("DEEPAI_BLOCKED_MODELS", "gpt-6.2-astra")
      .split(",")
      .map((s) => s.trim())
      .filter(Boolean),
    corsOrigin: envStr("ORCH_BRIDGE_CORS_ORIGIN", "*"),
  };

  if (fs.existsSync(configFile)) {
    try {
      const persisted = JSON.parse(fs.readFileSync(configFile, "utf8")) as MutableConfigPatch;
      applyConfigPatch(base, persisted);
    } catch {
      // ignore invalid persisted config file
    }
  }
  return base;
}

export function applyConfigPatch(cfg: RuntimeConfig, patch: MutableConfigPatch): RuntimeConfig {
  if (typeof patch.defaultModel === "string" && patch.defaultModel.trim()) {
    cfg.defaultModel = patch.defaultModel.trim();
  }
  if (typeof patch.fallbackModel === "string") {
    cfg.fallbackModel = patch.fallbackModel.trim();
  }
  if (typeof patch.runtimeMode === "string" && patch.runtimeMode.trim()) {
    cfg.runtimeMode = patch.runtimeMode.trim();
  }
  if (typeof patch.quotaMinSeconds === "number" && patch.quotaMinSeconds >= 60) {
    cfg.quotaMinSeconds = Math.floor(patch.quotaMinSeconds);
  }
  if (typeof patch.overloadFirstSeconds === "number" && patch.overloadFirstSeconds >= 60) {
    cfg.overloadFirstSeconds = Math.floor(patch.overloadFirstSeconds);
  }
  if (typeof patch.overloadRepeatSeconds === "number" && patch.overloadRepeatSeconds >= 60) {
    cfg.overloadRepeatSeconds = Math.floor(patch.overloadRepeatSeconds);
  }
  if (typeof patch.modelDenySeconds === "number" && patch.modelDenySeconds >= 0) {
    cfg.modelDenySeconds = Math.floor(patch.modelDenySeconds);
  }
  if (typeof patch.queueTimeoutSeconds === "number" && patch.queueTimeoutSeconds >= 0) {
    cfg.queueTimeoutSeconds = Math.floor(patch.queueTimeoutSeconds);
  }
  if (typeof patch.maxConcurrencyPerProfile === "number" && patch.maxConcurrencyPerProfile >= 1) {
    cfg.maxConcurrencyPerProfile = Math.min(32, Math.floor(patch.maxConcurrencyPerProfile));
  }
  if (typeof patch.strictTools === "boolean") cfg.strictTools = patch.strictTools;
  if (typeof patch.logBodies === "boolean") cfg.logBodies = patch.logBodies;
  if (typeof patch.logStreamEvents === "boolean") cfg.logStreamEvents = patch.logStreamEvents;
  if (patch.modelAliases && typeof patch.modelAliases === "object") {
    const clean: Record<string, string> = {};
    for (const [k, v] of Object.entries(patch.modelAliases)) {
      if (typeof v === "string" && k.trim() && v.trim()) clean[k.trim()] = v.trim();
    }
    cfg.modelAliases = clean;
  }
  if (Array.isArray(patch.blockedModels)) {
    cfg.blockedModels = patch.blockedModels.map((s) => String(s).trim()).filter(Boolean);
  }
  if (typeof patch.corsOrigin === "string") cfg.corsOrigin = patch.corsOrigin.trim() || "*";
  return cfg;
}

export function saveConfigPatch(cfg: RuntimeConfig): void {
  const persisted: MutableConfigPatch = {
    defaultModel: cfg.defaultModel,
    fallbackModel: cfg.fallbackModel,
    runtimeMode: cfg.runtimeMode,
    quotaMinSeconds: cfg.quotaMinSeconds,
    overloadFirstSeconds: cfg.overloadFirstSeconds,
    overloadRepeatSeconds: cfg.overloadRepeatSeconds,
    modelDenySeconds: cfg.modelDenySeconds,
    queueTimeoutSeconds: cfg.queueTimeoutSeconds,
    maxConcurrencyPerProfile: cfg.maxConcurrencyPerProfile,
    strictTools: cfg.strictTools,
    logBodies: cfg.logBodies,
    logStreamEvents: cfg.logStreamEvents,
    modelAliases: cfg.modelAliases,
    blockedModels: cfg.blockedModels,
    corsOrigin: cfg.corsOrigin,
  };
  fs.mkdirSync(path.dirname(cfg.configFile), { recursive: true });
  fs.writeFileSync(cfg.configFile, JSON.stringify(persisted, null, 2));
}

export function redactConfig(cfg: RuntimeConfig): Record<string, unknown> {
  return {
    bindHost: cfg.bindHost,
    bindPort: cfg.bindPort,
    authEnabled: Boolean(cfg.apiKey),
    defaultModel: cfg.defaultModel,
    fallbackModel: cfg.fallbackModel,
    runtimeMode: cfg.runtimeMode,
    quotaMinSeconds: cfg.quotaMinSeconds,
    overloadFirstSeconds: cfg.overloadFirstSeconds,
    overloadRepeatSeconds: cfg.overloadRepeatSeconds,
    modelDenySeconds: cfg.modelDenySeconds,
    queueTimeoutSeconds: cfg.queueTimeoutSeconds,
    maxConcurrencyPerProfile: cfg.maxConcurrencyPerProfile,
    strictTools: cfg.strictTools,
    logBodies: cfg.logBodies,
    logStreamEvents: cfg.logStreamEvents,
    modelAliases: cfg.modelAliases,
    blockedModels: cfg.blockedModels,
    corsOrigin: cfg.corsOrigin,
  };
}
