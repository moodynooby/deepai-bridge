import crypto from "node:crypto";
import {
  buildUsage,
  formatOpenAIMessages,
  IncrementalToolCallParser,
  parseToolCalls,
} from "../core/formatting.ts";
import { classifyError, errorClassToHttpStatus } from "../core/health.ts";
import {
  bodyLogFields,
  collectRun,
  iterRunEvents,
  jsonResponse,
  parseJsonBody,
  resolveRequestModel,
  sseHeaders,
  StreamTrace,
  startRun,
  type ServerContext,
} from "./shared.ts";

/**
 * Anthropic Messages API (`/v1/messages`) compatibility layer.
 * Allows Claude Code and Anthropic-only clients to talk directly to DeepAI Code.
 */
export async function handleAnthropicMessages(
  ctx: ServerContext,
  req: Request,
): Promise<Response> {
  const t0 = Date.now();
  const parsed = await parseJsonBody(req);
  if (!parsed.ok) {
    ctx.journal.write({
      route: "/v1/messages",
      error: parsed.message,
      ms: Date.now() - t0,
      status: parsed.status,
      ...(parsed.code ? { code: parsed.code } : {}),
      ...bodyLogFields(ctx.cfg, parsed.rawBody),
    });
    return jsonResponse(
      { type: "error", error: { type: parsed.type, message: parsed.message } },
      parsed.status,
      ctx.cfg.corsOrigin,
    );
  }

  const { rawBody, body } = parsed;
  const { requestedModel, resolvedModel } = resolveRequestModel(ctx.cfg, body);
  const stream = body.stream === true;
  const tools = Array.isArray(body.tools) && body.tools.length > 0 ? body.tools : undefined;
  const hasTools = Boolean(tools);

  const messages: Array<Record<string, unknown>> = [];
  if (typeof body.system === "string" && body.system.trim()) {
    messages.push({ role: "system", content: body.system });
  } else if (Array.isArray(body.system)) {
    const sysText = body.system
      .map((b) => (b && typeof b === "object" ? String((b as { text?: unknown }).text ?? "") : ""))
      .filter(Boolean)
      .join("\n");
    if (sysText) messages.push({ role: "system", content: sysText });
  }

  const rawMessages = Array.isArray(body.messages) ? body.messages : [];
  for (const m of rawMessages) {
    if (!m || typeof m !== "object") continue;
    const obj = m as Record<string, unknown>;
    const role = String(obj.role ?? "user");
    const content = obj.content;
    if (Array.isArray(content)) {
      const toolResults = content.filter(
        (b) => b && typeof b === "object" && (b as { type?: string }).type === "tool_result",
      );
      if (toolResults.length > 0) {
        for (const tr of toolResults) {
          const t = tr as Record<string, unknown>;
          messages.push({
            role: "tool",
            tool_call_id: String(t.tool_use_id ?? ""),
            content: typeof t.content === "string" ? t.content : JSON.stringify(t.content ?? ""),
          });
        }
        continue;
      }
      const toolUses = content.filter(
        (b) => b && typeof b === "object" && (b as { type?: string }).type === "tool_use",
      );
      if (role === "assistant" && toolUses.length > 0) {
        const textBlocks = content.filter(
          (b) => b && typeof b === "object" && (b as { type?: string }).type === "text",
        );
        messages.push({
          role: "assistant",
          content: textBlocks.map((b) => String((b as { text?: unknown }).text ?? "")).join("\n"),
          tool_calls: toolUses.map((tu) => {
            const u = tu as Record<string, unknown>;
            return {
              id: String(u.id ?? ""),
              type: "function",
              function: { name: u.name, arguments: u.input ?? {} },
            };
          }),
        });
        continue;
      }
    }
    messages.push({ role, content });
  }

  const formatted = formatOpenAIMessages(messages, {
    tools,
    toolChoice: body.tool_choice,
    maxTokens: typeof body.max_tokens === "number" ? body.max_tokens : undefined,
    stop: Array.isArray(body.stop_sequences) ? (body.stop_sequences as string[]) : undefined,
  });

  const started = await startRun(ctx, {
    route: "/v1/messages",
    requestedModel,
    resolvedModel,
    text: formatted.text,
    attachments: formatted.attachments,
    hasTools,
    toolNames: formatted.toolNames,
    requestBody: rawBody,
    signal: req.signal,
    t0,
  });
  if (!started.ok) {
    return jsonResponse(
      {
        type: "error",
        error: {
          type: started.cls === "quota" ? "rate_limit_error" : "api_error",
          message: started.message,
        },
      },
      started.status,
      ctx.cfg.corsOrigin,
    );
  }
  const { handle } = started;

  const msgId = `msg_${crypto.randomUUID().replace(/-/g, "").slice(0, 24)}`;

  if (stream) {
    const encoder = new TextEncoder();
    const readable = new ReadableStream<Uint8Array>({
      async start(controller) {
        const emit = (event: string, data: unknown) => {
          controller.enqueue(encoder.encode(`event: ${event}\ndata: ${JSON.stringify(data)}\n\n`));
        };
        const parser = hasTools ? new IncrementalToolCallParser() : null;
        const textAcc: string[] = [];
        const reasoningAcc: string[] = [];
        const streamTrace = ctx.cfg.logStreamEvents ? new StreamTrace() : null;
        let blockIndex = -1;
        let textBlockOpen = false;
        let thinkingBlockOpen = false;
        let thinkingBlockIndex = -1;
        let toolCallsN = 0;

        const openTextBlock = () => {
          if (textBlockOpen) return;
          blockIndex += 1;
          textBlockOpen = true;
          emit("content_block_start", {
            type: "content_block_start",
            index: blockIndex,
            content_block: { type: "text", text: "" },
          });
        };

        const closeTextBlock = () => {
          if (!textBlockOpen) return;
          emit("content_block_stop", { type: "content_block_stop", index: blockIndex });
          textBlockOpen = false;
        };

        const openThinkingBlock = () => {
          if (thinkingBlockOpen) return;
          thinkingBlockIndex += 1;
          thinkingBlockOpen = true;
          emit("content_block_start", {
            type: "content_block_start",
            index: thinkingBlockIndex,
            content_block: { type: "thinking", thinking: "", signature: null },
          });
        };

        const closeThinkingBlock = () => {
          if (!thinkingBlockOpen) return;
          emit("content_block_stop", { type: "content_block_stop", index: thinkingBlockIndex });
          thinkingBlockOpen = false;
        };

        const emitParsedEvents = (events: ReturnType<IncrementalToolCallParser["push"]>) => {
          for (const pe of events) {
            if (pe.type === "text" && pe.text) {
              openTextBlock();
              emit("content_block_delta", {
                type: "content_block_delta",
                index: blockIndex,
                delta: { type: "text_delta", text: pe.text },
              });
            } else if (pe.type === "tool_call") {
              closeTextBlock();
              blockIndex += 1;
              toolCallsN += 1;
              emit("content_block_start", {
                type: "content_block_start",
                index: blockIndex,
                content_block: {
                  type: "tool_use",
                  id: pe.call.id,
                  name: pe.call.function.name,
                  input: {},
                },
              });
              emit("content_block_delta", {
                type: "content_block_delta",
                index: blockIndex,
                delta: { type: "input_json_delta", partial_json: pe.call.function.arguments },
              });
              emit("content_block_stop", { type: "content_block_stop", index: blockIndex });
            }
          }
        };

        let streamErr: string | null = null;
        try {
          emit("message_start", {
            type: "message_start",
            message: {
              id: msgId,
              type: "message",
              role: "assistant",
              model: handle.usedModel,
              content: [],
              stop_reason: null,
              usage: { input_tokens: 0, output_tokens: 0 },
            },
          });
          for await (const ev of iterRunEvents(handle)) {
            streamTrace?.record(ev);
            if (ev.type === "thought" && ev.text) {
              reasoningAcc.push(ev.text);
              openThinkingBlock();
              emit("content_block_delta", {
                type: "content_block_delta",
                index: thinkingBlockIndex,
                delta: { type: "thinking_delta", thinking: ev.text },
              });
            } else if (ev.type === "delta" && ev.text) {
              textAcc.push(ev.text);
              if (!parser) {
                openTextBlock();
                emit("content_block_delta", {
                  type: "content_block_delta",
                  index: blockIndex,
                  delta: { type: "text_delta", text: ev.text },
                });
              } else {
                emitParsedEvents(parser.push(ev.text));
              }
            } else if (ev.type === "error") {
              streamErr = ev.error ?? "Stream error";
            }
          }
          if (parser && !streamErr) {
            emitParsedEvents(parser.flush());
          }
          closeThinkingBlock();
          if (blockIndex < 0) {
            openTextBlock();
          }
          closeTextBlock();
          const stopReason = toolCallsN > 0 ? "tool_use" : "end_turn";
          const usage = buildUsage(formatted.text, textAcc.join(""));
          emit("message_delta", {
            type: "message_delta",
            delta: { stop_reason: stopReason, stop_sequence: null },
            usage: { output_tokens: usage.completion_tokens },
          });
          emit("message_stop", { type: "message_stop" });
          ctx.journal.write({
            route: "/v1/messages",
            kind: "stream_end",
            profile: handle.profile.label,
            model: requestedModel,
            used_model: handle.usedModel,
            fallback_model: handle.usedModel !== resolvedModel ? handle.usedModel : null,
            stream: true,
            tools_offered: formatted.toolNames,
            tool_calls_n: toolCallsN,
            finish_reason: stopReason,
            usage,
            attempts: handle.attempts,
            error: streamErr,
            ms: Date.now() - t0,
            status: 200,
            ...(streamTrace ? { stream_trace: streamTrace.snapshot() } : {}),
            ...bodyLogFields(ctx.cfg, rawBody, textAcc.join("")),
          });
        } finally {
          handle.release();
          controller.close();
        }
      },
      cancel() {
        handle.release();
      },
    });
    return new Response(readable, { status: 200, headers: sseHeaders(ctx.cfg.corsOrigin) });
  }

  const { text: fullText, reasoning: reasoningText, error: runErr } = await collectRun(handle);
  if (runErr && !fullText) {
    const cls = classifyError(runErr);
    const status = errorClassToHttpStatus(cls);
    ctx.journal.write({
      route: "/v1/messages",
      profile: handle.profile.label,
      model: requestedModel,
      used_model: handle.usedModel,
      attempts: handle.attempts,
      error: runErr,
      error_class: cls,
      ms: Date.now() - t0,
      status,
      ...bodyLogFields(ctx.cfg, rawBody, fullText),
    });
    return jsonResponse(
      { type: "error", error: { type: "api_error", message: runErr } },
      status,
      ctx.cfg.corsOrigin,
    );
  }

  const content: Array<Record<string, unknown>> = [];
  let stopReason = "end_turn";

  if (reasoningText) {
    content.push({ type: "thinking", thinking: reasoningText });
  }
  if (hasTools) {
    const { calls, cleaned } = parseToolCalls(fullText);
    if (cleaned) content.push({ type: "text", text: cleaned });
    if (calls.length > 0) {
      stopReason = "tool_use";
      for (const c of calls) {
        let inputObj: unknown = {};
        try {
          inputObj = JSON.parse(c.function.arguments);
        } catch {
          inputObj = { raw: c.function.arguments };
        }
        content.push({
          type: "tool_use",
          id: c.id,
          name: c.function.name,
          input: inputObj,
        });
      }
    }
  }
  if (content.length === 0 || (!hasTools && fullText)) {
    content.push({ type: "text", text: fullText });
  }

  const usage = buildUsage(formatted.text, fullText, reasoningText);
  ctx.journal.write({
    route: "/v1/messages",
    profile: handle.profile.label,
    model: requestedModel,
    used_model: handle.usedModel,
    fallback_model: handle.usedModel !== resolvedModel ? handle.usedModel : null,
    stream: false,
    tools_offered: formatted.toolNames,
    usage,
    attempts: handle.attempts,
    ms: Date.now() - t0,
    status: 200,
    ...bodyLogFields(ctx.cfg, rawBody, fullText),
  });

  return jsonResponse(
    {
      id: msgId,
      type: "message",
      role: "assistant",
      model: handle.usedModel,
      content,
      stop_reason: stopReason,
      stop_sequence: null,
      usage: {
        input_tokens: usage.prompt_tokens,
        output_tokens: usage.completion_tokens,
      },
    },
    200,
    ctx.cfg.corsOrigin,
  );
}
