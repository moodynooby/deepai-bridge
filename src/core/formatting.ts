import crypto from "node:crypto";
import { encode as encodeTokens } from "gpt-tokenizer";

export interface FormattedAttachment {
  type: "image" | "file";
  mimeType?: string;
  url?: string;
  data?: string;
  name?: string;
}

export interface FormattedPrompt {
  text: string;
  attachments: FormattedAttachment[];
  toolNames: string[];
}

export interface ParsedToolCall {
  id: string;
  type: "function";
  function: {
    name: string;
    arguments: string;
  };
}

export interface TokenUsage {
  prompt_tokens: number;
  completion_tokens: number;
  total_tokens: number;
}

/** Exact BPE token count via `gpt-tokenizer` (cl100k/o200k), falling back to chars/4. */
export function estimateTokens(text: string): number {
  if (!text) return 0;
  try {
    return encodeTokens(text).length;
  } catch {
    return Math.max(1, Math.ceil(text.length / 4));
  }
}

export function buildUsage(promptText: string, completionText: string, reasoningText = ""): TokenUsage {
  const prompt_tokens = estimateTokens(promptText);
  const completion_tokens = estimateTokens(completionText) + estimateTokens(reasoningText);
  return {
    prompt_tokens,
    completion_tokens,
    total_tokens: prompt_tokens + completion_tokens,
  };
}

function parseDataUrl(url: string): { mimeType: string; data: string } | null {
  const m = /^data:([^;,]+);base64,(.+)$/s.exec(url);
  if (!m) return null;
  return { mimeType: m[1]!, data: m[2]! };
}

export function extractContentAndAttachments(
  content: unknown,
  attachments: FormattedAttachment[],
): string {
  if (content === null || content === undefined) return "";
  if (typeof content === "string") return content;
  if (!Array.isArray(content)) return JSON.stringify(content);

  const lines: string[] = [];
  for (const item of content) {
    if (!item || typeof item !== "object") continue;
    const obj = item as Record<string, unknown>;
    const type = String(obj.type ?? "");
    if (type === "text" || type === "input_text" || type === "output_text") {
      if (typeof obj.text === "string") lines.push(obj.text);
    } else if (type === "image_url" || type === "input_image") {
      const imgObj = obj.image_url;
      const url =
        typeof imgObj === "string"
          ? imgObj
          : typeof imgObj === "object" && imgObj !== null
            ? String((imgObj as Record<string, unknown>).url ?? "")
            : typeof obj.url === "string"
              ? obj.url
              : "";
      if (url) {
        const parsed = parseDataUrl(url);
        if (parsed) {
          attachments.push({ type: "image", mimeType: parsed.mimeType, data: parsed.data });
        } else {
          attachments.push({ type: "image", url });
        }
        lines.push(`[Image attached: ${parsed ? parsed.mimeType : url.slice(0, 80)}]`);
      }
    } else if (type === "image" && obj.source && typeof obj.source === "object") {
      // Anthropic image block
      const src = obj.source as Record<string, unknown>;
      if (src.type === "base64" && typeof src.data === "string") {
        const mimeType = String(src.media_type ?? "image/png");
        attachments.push({ type: "image", mimeType, data: src.data });
        lines.push(`[Image attached: ${mimeType}]`);
      }
    } else if (type === "file" || type === "input_file") {
      const fileData = typeof obj.file_data === "string" ? obj.file_data : "";
      const filename = typeof obj.filename === "string" ? obj.filename : "attachment";
      if (fileData) {
        attachments.push({ type: "file", name: filename, data: fileData });
      }
      lines.push(`[File attached: ${filename}]`);
    }
  }
  return lines.join("\n");
}

export function extractToolNames(tools?: unknown[]): string[] {
  if (!Array.isArray(tools)) return [];
  const names: string[] = [];
  for (const t of tools) {
    if (!t || typeof t !== "object") continue;
    const obj = t as Record<string, unknown>;
    const fn = obj.function as Record<string, unknown> | undefined;
    const name = typeof fn?.name === "string" ? fn.name : typeof obj.name === "string" ? obj.name : "";
    if (name) names.push(name);
  }
  return names;
}

export function formatToolChoiceInstruction(toolChoice: unknown): string {
  if (!toolChoice) return "";
  if (toolChoice === "none") {
    return "Do NOT call any caller tools for this response; answer directly in text.";
  }
  if (toolChoice === "required") {
    return "You MUST call at least one of the caller's tools in this response using <tool_call>...</tool_call>.";
  }
  if (typeof toolChoice === "object" && toolChoice !== null) {
    const obj = toolChoice as Record<string, unknown>;
    const fn = obj.function as Record<string, unknown> | undefined;
    const name = typeof fn?.name === "string" ? fn.name : typeof obj.name === "string" ? obj.name : "";
    if (name) {
      return `You MUST call the caller tool named "${name}" using <tool_call>{"name": "${name}", "arguments": {...}}</tool_call>.`;
    }
  }
  return "";
}

export function formatOpenAIMessages(
  messages: unknown[],
  options?: {
    tools?: unknown[];
    toolChoice?: unknown;
    responseFormat?: unknown;
    temperature?: number;
    maxTokens?: number;
    stop?: string | string[];
  },
): FormattedPrompt {
  const parts: string[] = [];
  const attachments: FormattedAttachment[] = [];
  const tools = options?.tools;
  const toolNames = extractToolNames(tools);

  if (Array.isArray(tools) && tools.length > 0 && options?.toolChoice !== "none") {
    const defs = tools
      .map((t) => {
        if (!t || typeof t !== "object") return null;
        const obj = t as Record<string, unknown>;
        const fn = (obj.type === "function" ? obj.function : obj) as Record<string, unknown> | undefined;
        if (!fn || typeof fn.name !== "string") return null;
        return {
          name: fn.name,
          description: fn.description ?? "",
          parameters: fn.parameters ?? fn.input_schema ?? {},
        };
      })
      .filter(Boolean);

    const choiceLine = formatToolChoiceInstruction(options?.toolChoice);
    parts.push(
      [
        "You are answering through an OpenAI-compatible API.",
        "Do NOT execute local tools yourself.",
        "If you need to call any of the caller's tools below, emit one or more blocks in this exact format:",
        '<tool_call>{"name": "<tool_name>", "arguments": {<json_args>}}</tool_call>',
        choiceLine,
        "",
        `Available caller tools:\n${JSON.stringify(defs)}`,
      ]
        .filter((l) => l !== "")
        .join("\n"),
    );
  }

  if (options?.responseFormat && typeof options.responseFormat === "object") {
    const rf = options.responseFormat as Record<string, unknown>;
    if (rf.type === "json_object") {
      parts.push("Respond ONLY with a valid JSON object. No markdown fences or extra text.");
    } else if (rf.type === "json_schema" && rf.json_schema) {
      parts.push(
        `Respond ONLY with valid JSON conforming to this schema (no markdown fences):\n${JSON.stringify(rf.json_schema)}`,
      );
    }
  }

  const hints: string[] = [];
  if (typeof options?.maxTokens === "number") hints.push(`Target max length: ~${options.maxTokens} tokens.`);
  if (options?.stop) {
    const stops = Array.isArray(options.stop) ? options.stop : [options.stop];
    if (stops.length > 0) hints.push(`Stop generating if you reach: ${stops.map((s) => JSON.stringify(s)).join(", ")}.`);
  }
  if (hints.length > 0) parts.push(hints.join(" "));

  for (const m of messages) {
    if (!m || typeof m !== "object") continue;
    const obj = m as Record<string, unknown>;
    const role = String(obj.role ?? "user");
    const contentText = extractContentAndAttachments(obj.content, attachments);

    if (role === "system" || role === "developer") {
      parts.push(`[System]\n${contentText}`);
    } else if (role === "assistant") {
      const tcList = Array.isArray(obj.tool_calls) ? obj.tool_calls : [];
      if (tcList.length > 0) {
        const tcLines = tcList.map((tc) => {
          const tcObj = tc as Record<string, unknown>;
          const f = tcObj.function as Record<string, unknown> | undefined;
          let argsVal: unknown = f?.arguments ?? {};
          if (typeof argsVal === "string") {
            try {
              argsVal = JSON.parse(argsVal);
            } catch {
              // keep raw string
            }
          }
          return `<tool_call>${JSON.stringify({ name: f?.name ?? null, arguments: argsVal })}</tool_call>`;
        });
        parts.push(`[Assistant]\n${contentText}\n${tcLines.join("\n")}`.trim());
      } else {
        parts.push(`[Assistant]\n${contentText}`);
      }
    } else if (role === "tool") {
      const id = String(obj.tool_call_id ?? "");
      parts.push(`[Tool Result (${id})]\n${contentText}`);
    } else {
      parts.push(`[User]\n${contentText}`);
    }
  }

  return {
    text: parts.join("\n\n"),
    attachments,
    toolNames,
  };
}

const TOOL_CALL_OPEN = "<tool_call>";
const TOOL_CALL_CLOSE = "</tool_call>";

export function parseSingleToolCall(rawJson: string): ParsedToolCall | null {
  try {
    const obj = JSON.parse(rawJson.trim()) as Record<string, unknown>;
    const fn = obj.function as Record<string, unknown> | undefined;
    const name = typeof obj.name === "string" ? obj.name : typeof fn?.name === "string" ? fn.name : "";
    if (!name) return null;
    const argsRaw = obj.arguments ?? fn?.arguments;
    const argsStr =
      typeof argsRaw === "string"
        ? argsRaw
        : argsRaw !== undefined
          ? JSON.stringify(argsRaw)
          : "{}";
    return {
      id: `call_${crypto.randomUUID().replace(/-/g, "").slice(0, 16)}`,
      type: "function",
      function: { name, arguments: argsStr },
    };
  } catch {
    return null;
  }
}

/**
 * Finds balanced-brace `{...}` substrings in text (handles one level of nesting).
 */
function findBalancedObjects(text: string): Array<{ start: number; end: number; raw: string }> {
  const results: Array<{ start: number; end: number; raw: string }> = [];
  let depth = 0;
  let start = -1;
  for (let i = 0; i < text.length; i++) {
    const ch = text[i];
    if (ch === "{") {
      if (depth === 0) start = i;
      depth += 1;
    } else if (ch === "}") {
      depth -= 1;
      if (depth === 0 && start >= 0) {
        results.push({ start, end: i + 1, raw: text.slice(start, i + 1) });
        start = -1;
      }
    }
  }
  return results;
}

/**
 * Extracts raw JSON tool calls of the form `{"name":"...","arguments":{...}}`
 * that appear in model text WITHOUT the `{"name":...}` wrapper delimiters.
 * Deduplicates identical (name, arguments) pairs to break repetition loops.
 */
export function extractRawToolCalls(text: string): { calls: ParsedToolCall[]; cleaned: string } {
  const calls: ParsedToolCall[] = [];
  const seen = new Set<string>();
  const objects = findBalancedObjects(text);
  const removals: Array<{ start: number; end: number }> = [];

  for (const obj of objects) {
    try {
      const parsed = JSON.parse(obj.raw) as Record<string, unknown>;
      const name = typeof parsed.name === "string" ? parsed.name : "";
      const args = parsed.arguments ?? {};
      if (!name) continue;
      const key = `${name}:${JSON.stringify(args)}`;
      if (seen.has(key)) continue; // dedupe repetition loops
      seen.add(key);
      calls.push({
        id: `call_${crypto.randomUUID().replace(/-/g, "").slice(0, 16)}`,
        type: "function",
        function: {
          name,
          arguments: typeof args === "string" ? args : JSON.stringify(args),
        },
      });
      removals.push({ start: obj.start, end: obj.end });
    } catch {
      // Not valid JSON or not a tool call — leave as text
    }
  }

  let cleaned = text;
  if (removals.length > 0) {
    removals.sort((a, b) => b.start - a.start);
    for (const r of removals) {
      cleaned = cleaned.slice(0, r.start) + cleaned.slice(r.end);
    }
    cleaned = cleaned.replace(/\s+/g, " ").trim();
  }
  return { calls, cleaned };
}

export function parseToolCalls(text: string): { calls: ParsedToolCall[]; cleaned: string } {
  const parser = new IncrementalToolCallParser();
  const events: Array<{ type: "text"; text: string } | { type: "tool_call"; call: ParsedToolCall }> = [];
  events.push(...parser.push(text), ...parser.flush());
  const calls: ParsedToolCall[] = [];
  const textParts: string[] = [];
  for (const ev of events) {
    if (ev.type === "tool_call") calls.push(ev.call);
    else textParts.push(ev.text);
  }
  let cleaned = textParts.join("").trim();

  // Also extract raw JSON tool calls (no delimiter wrapper) from model text,
  // and dedupe against delimiter-parsed calls.
  const existingKeys = new Set(calls.map((c) => `${c.function.name}:${c.function.arguments}`));
  const raw = extractRawToolCalls(cleaned);
  for (const c of raw.calls) {
    const key = `${c.function.name}:${c.function.arguments}`;
    if (existingKeys.has(key)) continue;
    existingKeys.add(key);
    calls.push(c);
  }
  cleaned = raw.cleaned;

  return { calls, cleaned };
}

export type StreamParseEvent =
  | { type: "text"; text: string }
  | { type: "tool_call"; call: ParsedToolCall };

/**
 * Incremental parser that streams prose immediately while holding back only a potential
 * `<tool_call>...</tool_call>` tag prefix/block.
 */
export class IncrementalToolCallParser {
  buffer: string;
  inTag: boolean;

  constructor() {
    this.buffer = "";
    this.inTag = false;
  }

  push(chunk: string): StreamParseEvent[] {
    const out: StreamParseEvent[] = [];
    this.buffer += chunk;

    while (this.buffer.length > 0) {
      if (!this.inTag) {
        const openIdx = this.buffer.indexOf(TOOL_CALL_OPEN);
        if (openIdx >= 0) {
          if (openIdx > 0) {
            out.push({ type: "text", text: this.buffer.slice(0, openIdx) });
          }
          this.buffer = this.buffer.slice(openIdx + TOOL_CALL_OPEN.length);
          this.inTag = true;
          continue;
        }
        // Check if buffer ends with a partial prefix of "<tool_call>"
        const keep = longestSuffixPrefix(this.buffer, TOOL_CALL_OPEN);
        const emitLen = this.buffer.length - keep;
        if (emitLen > 0) {
          out.push({ type: "text", text: this.buffer.slice(0, emitLen) });
          this.buffer = this.buffer.slice(emitLen);
        }
        break;
      } else {
        const closeIdx = this.buffer.indexOf(TOOL_CALL_CLOSE);
        if (closeIdx >= 0) {
          const inner = this.buffer.slice(0, closeIdx);
          this.buffer = this.buffer.slice(closeIdx + TOOL_CALL_CLOSE.length);
          this.inTag = false;
          const call = parseSingleToolCall(inner);
          if (call) {
            out.push({ type: "tool_call", call });
          } else {
            // Preserve unparseable block as text so nothing is silently lost
            out.push({ type: "text", text: `${TOOL_CALL_OPEN}${inner}${TOOL_CALL_CLOSE}` });
          }
          continue;
        }
        break;
      }
    }
    return out;
  }

  flush(): StreamParseEvent[] {
    const out: StreamParseEvent[] = [];
    if (this.buffer.length > 0) {
      if (this.inTag) {
        const call = parseSingleToolCall(this.buffer);
        if (call) out.push({ type: "tool_call", call });
        else out.push({ type: "text", text: `${TOOL_CALL_OPEN}${this.buffer}` });
      } else {
        out.push({ type: "text", text: this.buffer });
      }
      this.buffer = "";
      this.inTag = false;
    }
    return out;
  }
}

function longestSuffixPrefix(haystack: string, needle: string): number {
  const maxLen = Math.min(haystack.length, needle.length - 1);
  for (let len = maxLen; len > 0; len -= 1) {
    if (needle.startsWith(haystack.slice(haystack.length - len))) {
      return len;
    }
  }
  return 0;
}
