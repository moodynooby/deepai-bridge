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
 * OpenAI Responses API (`/v1/responses`) compatibility layer.
 * Translates `input` + `instructions` + `tools` to the shared DeepAI runner and
 * returns Responses API JSON or SSE events.
 */
export async function handleResponses(ctx: ServerContext, req: Request): Promise<Response> {
  const t0 = Date.now();
  const parsed = await parseJsonBody(req);
  if (!parsed.ok) {
    ctx.journal.write({
      route: "/v1/responses",
      error: parsed.message,
      ms: Date.now() - t0,
      status: parsed.status,
      ...(parsed.code ? { code: parsed.code } : {}),
      ...bodyLogFields(ctx.cfg, parsed.rawBody),
    });
    return jsonResponse(
      { error: { message: parsed.message, type: parsed.type } },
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
  if (typeof body.instructions === "string" && body.instructions.trim()) {
    messages.push({ role: "system", content: body.instructions });
  }
  const input = body.input;
  if (typeof input === "string") {
    messages.push({ role: "user", content: input });
  } else if (Array.isArray(input)) {
    for (const item of input) {
      if (typeof item === "string") {
        messages.push({ role: "user", content: item });
      } else if (item && typeof item === "object") {
        const obj = item as Record<string, unknown>;
        if (obj.type === "function_call_output") {
          messages.push({
            role: "tool",
            tool_call_id: String(obj.call_id ?? ""),
            content: typeof obj.output === "string" ? obj.output : JSON.stringify(obj.output ?? ""),
          });
        } else {
          messages.push({
            role: String(obj.role ?? "user"),
            content: obj.content ?? "",
          });
        }
      }
    }
  }

  const formatted = formatOpenAIMessages(messages, {
    tools,
    toolChoice: body.tool_choice,
    maxTokens: typeof body.max_output_tokens === "number" ? body.max_output_tokens : undefined,
  });

  const started = await startRun(ctx, {
    route: "/v1/responses",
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
      { error: { message: started.message, type: started.cls } },
      started.status,
      ctx.cfg.corsOrigin,
    );
  }
  const { handle } = started;

  const respId = `resp_${crypto.randomUUID().replace(/-/g, "").slice(0, 24)}`;
  const msgId = `msg_${crypto.randomUUID().replace(/-/g, "").slice(0, 24)}`;
  const createdAt = Math.floor(Date.now() / 1000);

  if (stream) {
    const encoder = new TextEncoder();
    const readable = new ReadableStream<Uint8Array>({
      async start(controller) {
        const emit = (event: string, data: unknown) => {
          controller.enqueue(encoder.encode(`event: ${event}\ndata: ${JSON.stringify(data)}\n\n`));
        };
        const parser = hasTools ? new IncrementalToolCallParser() : null;
        const textAcc: string[] = [];
        const streamTrace = ctx.cfg.logStreamEvents ? new StreamTrace() : null;
        const outputItems: Array<Record<string, unknown>> = [];
        let outputIndex = 0;
        let textItemOpen = false;
        let currentMsgId = msgId;
        let currentTextParts: string[] = [];
        let toolCallsN = 0;
        let streamErr: string | null = null;

        const openTextItem = () => {
          if (textItemOpen) return;
          currentMsgId = outputIndex === 0 ? msgId : `msg_${crypto.randomUUID().replace(/-/g, "").slice(0, 24)}`;
          currentTextParts = [];
          textItemOpen = true;
          emit("response.output_item.added", {
            type: "response.output_item.added",
            output_index: outputIndex,
            item: {
              id: currentMsgId,
              type: "message",
              role: "assistant",
              status: "in_progress",
              content: [],
            },
          });
        };

        const closeTextItem = () => {
          if (!textItemOpen) return;
          const itemText = currentTextParts.join("");
          emit("response.output_text.done", {
            type: "response.output_text.done",
            item_id: currentMsgId,
            output_index: outputIndex,
            content_index: 0,
            text: itemText,
          });
          const item = {
            id: currentMsgId,
            type: "message",
            role: "assistant",
            status: "completed",
            content: [{ type: "output_text", text: itemText, annotations: [] }],
          };
          emit("response.output_item.done", {
            type: "response.output_item.done",
            output_index: outputIndex,
            item,
          });
          outputItems.push(item);
          outputIndex += 1;
          textItemOpen = false;
          currentTextParts = [];
        };

        const emitParsedEvents = (events: ReturnType<IncrementalToolCallParser["push"]>) => {
          for (const pe of events) {
            if (pe.type === "text" && pe.text) {
              openTextItem();
              currentTextParts.push(pe.text);
              emit("response.output_text.delta", {
                type: "response.output_text.delta",
                item_id: currentMsgId,
                output_index: outputIndex,
                content_index: 0,
                delta: pe.text,
              });
            } else if (pe.type === "tool_call") {
              closeTextItem();
              const itemId = `fc_${pe.call.id}`;
              toolCallsN += 1;
              emit("response.output_item.added", {
                type: "response.output_item.added",
                output_index: outputIndex,
                item: {
                  id: itemId,
                  type: "function_call",
                  call_id: pe.call.id,
                  name: pe.call.function.name,
                  arguments: "",
                  status: "in_progress",
                },
              });
              emit("response.function_call_arguments.delta", {
                type: "response.function_call_arguments.delta",
                item_id: itemId,
                output_index: outputIndex,
                delta: pe.call.function.arguments,
              });
              emit("response.function_call_arguments.done", {
                type: "response.function_call_arguments.done",
                item_id: itemId,
                output_index: outputIndex,
                arguments: pe.call.function.arguments,
              });
              const fcItem = {
                id: itemId,
                type: "function_call",
                call_id: pe.call.id,
                name: pe.call.function.name,
                arguments: pe.call.function.arguments,
                status: "completed",
              };
              emit("response.output_item.done", {
                type: "response.output_item.done",
                output_index: outputIndex,
                item: fcItem,
              });
              outputItems.push(fcItem);
              outputIndex += 1;
            }
          }
        };

        try {
          emit("response.created", {
            type: "response.created",
            response: { id: respId, object: "response", status: "in_progress", model: handle.usedModel, created_at: createdAt },
          });
          for await (const ev of iterRunEvents(handle)) {
            streamTrace?.record(ev);
            if (ev.type === "delta" && ev.text) {
              textAcc.push(ev.text);
              if (!parser) {
                openTextItem();
                currentTextParts.push(ev.text);
                emit("response.output_text.delta", {
                  type: "response.output_text.delta",
                  item_id: currentMsgId,
                  output_index: outputIndex,
                  content_index: 0,
                  delta: ev.text,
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
          closeTextItem();
          if (outputItems.length === 0) {
            openTextItem();
            closeTextItem();
          }
          const fullText = textAcc.join("");
          const usage = buildUsage(formatted.text, fullText);
          emit("response.completed", {
            type: "response.completed",
            response: {
              id: respId,
              object: "response",
              status: "completed",
              model: handle.usedModel,
              created_at: createdAt,
              output: outputItems,
              usage: {
                input_tokens: usage.prompt_tokens,
                output_tokens: usage.completion_tokens,
                total_tokens: usage.total_tokens,
              },
            },
          });
          ctx.journal.write({
            route: "/v1/responses",
            kind: "stream_end",
            profile: handle.profile.label,
            model: requestedModel,
            used_model: handle.usedModel,
            fallback_model: handle.usedModel !== resolvedModel ? handle.usedModel : null,
            stream: true,
            tools_offered: formatted.toolNames,
            tool_calls_n: toolCallsN,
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
      route: "/v1/responses",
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
    return jsonResponse({ error: { message: runErr, type: cls } }, status, ctx.cfg.corsOrigin);
  }

  const outputText = reasoningText ? `${reasoningText}\n\n${fullText}` : fullText;

  const output: Array<Record<string, unknown>> = [];
  if (hasTools) {
    const { calls, cleaned } = parseToolCalls(fullText);
    if (cleaned) {
      output.push({
        id: msgId,
        type: "message",
        role: "assistant",
        content: [{ type: "output_text", text: cleaned, annotations: [] }],
      });
    }
    for (const c of calls) {
      output.push({
        id: `fc_${c.id}`,
        type: "function_call",
        call_id: c.id,
        name: c.function.name,
        arguments: c.function.arguments,
      });
    }
  }
  if (output.length === 0) {
    output.push({
      id: msgId,
      type: "message",
      role: "assistant",
      content: [{ type: "output_text", text: outputText, annotations: [] }],
    });
  }
  const usage = buildUsage(formatted.text, outputText);
  ctx.journal.write({
    route: "/v1/responses",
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
      id: respId,
      object: "response",
      created_at: createdAt,
      status: "completed",
      model: handle.usedModel,
      output,
      output_text: fullText,
      usage: {
        input_tokens: usage.prompt_tokens,
        output_tokens: usage.completion_tokens,
        total_tokens: usage.total_tokens,
      },
    },
    200,
    ctx.cfg.corsOrigin,
  );
}
