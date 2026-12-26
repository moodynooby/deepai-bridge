import fs from "node:fs";
import path from "node:path";
import type { RuntimeConfig } from "./config.ts";
import type { Profile } from "./profiles.ts";

export interface ModelInfo {
  id: string;
  object: "model";
  created: number;
  owned_by: string;
  context_length: number;
  profiles: string[];
  alias_for?: string;
}

const FALLBACK_MODELS = [
  "nemotron-3.5-lightning-free",
  "deepseek-v4.1-flash",
  "glm-5.3-flash",
];

export function stripProviderPrefix(model: string): string {
  return model.startsWith("deepai/") ? model.slice("deepai/".length) : model;
}

export function normalizeModelForDeepAI(model: string, defaultModel: string): string {
  const m = (model || defaultModel).trim() || defaultModel.trim();
  return m.includes("/") ? m : `deepai/${m}`;
}

export function resolveModelAlias(cfg: RuntimeConfig, requested: string): string {
  const clean = stripProviderPrefix(requested.trim() || cfg.defaultModel);
  const direct = cfg.modelAliases[requested.trim()] ?? cfg.modelAliases[clean];
  return stripProviderPrefix(direct || clean);
}

export function readProfileModels(baseDir: string): Array<{ id: string; contextWindow: number }> {
  const file = path.join(baseDir, "userdata", "deepai", "pi", "deepai", "models.json");
  try {
    const raw = fs.readFileSync(file, "utf8");
    const parsed = JSON.parse(raw) as {
      providers?: { deepai?: { models?: Array<{ id?: string; contextWindow?: number }> } };
    };
    const arr = parsed.providers?.deepai?.models;
    if (!Array.isArray(arr)) return [];
    const out: Array<{ id: string; contextWindow: number }> = [];
    for (const item of arr) {
      if (typeof item?.id === "string" && item.id.trim()) {
        out.push({
          id: item.id.trim(),
          contextWindow: typeof item.contextWindow === "number" ? item.contextWindow : 320_000,
        });
      }
    }
    return out;
  } catch {
    return [];
  }
}

export function loadUnionModels(cfg: RuntimeConfig, profiles: Profile[]): {
  models: ModelInfo[];
  availability: Record<string, string[]>;
} {
  const blocked = new Set(cfg.blockedModels);
  const byId = new Map<string, ModelInfo>();
  const availability: Record<string, string[]> = {};

  for (const p of profiles) {
    const items = readProfileModels(p.baseDir);
    const ids: string[] = [];
    for (const item of items) {
      if (blocked.has(item.id)) continue;
      ids.push(item.id);
      const existing = byId.get(item.id);
      if (existing) {
        if (!existing.profiles.includes(p.label)) existing.profiles.push(p.label);
        if (item.contextWindow > existing.context_length) {
          existing.context_length = item.contextWindow;
        }
      } else {
        byId.set(item.id, {
          id: item.id,
          object: "model",
          created: 1700000000,
          owned_by: "deepai",
          context_length: item.contextWindow,
          profiles: [p.label],
        });
      }
    }
    availability[p.label] = ids;
  }

  if (byId.size === 0) {
    for (const id of FALLBACK_MODELS) {
      if (blocked.has(id)) continue;
      byId.set(id, {
        id,
        object: "model",
        created: 1700000000,
        owned_by: "deepai",
        context_length: 320_000,
        profiles: profiles.map((p) => p.label),
      });
    }
  }

  for (const [alias, target] of Object.entries(cfg.modelAliases)) {
    const cleanTarget = stripProviderPrefix(target);
    const targetInfo = byId.get(cleanTarget);
    if (!byId.has(alias)) {
      byId.set(alias, {
        id: alias,
        object: "model",
        created: 1700000000,
        owned_by: "deepai-alias",
        context_length: targetInfo?.context_length ?? 320_000,
        profiles: targetInfo ? [...targetInfo.profiles] : profiles.map((p) => p.label),
        alias_for: cleanTarget,
      });
    }
  }

  return {
    models: Array.from(byId.values()).sort((a, b) => a.id.localeCompare(b.id)),
    availability,
  };
}
