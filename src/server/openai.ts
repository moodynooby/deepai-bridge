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

export async function handleChatCompletions(
  ctx: ServerContext,
  req: Request,
): Promise<Response> {
  const t0 = Date.now();
  const parsed = await parseJsonBody(req);
  if (!parsed.ok) {
    ctx.journal.write({
      route: "/v1/chat/completions",
      error: parsed.message,
      ms: Date.now() - t0,
      status: parsed.status,
      ...(parsed.code ? { code: parsed.code } : {}),
      ...bodyLogFields(ctx.cfg, parsed.rawBody),
    });
    const errObj: Record<string, string> = { message: parsed.message };
    if (parsed.code) errObj.code = parsed.code;
    else errObj.type = parsed.type;
    return jsonResponse({ error: errObj }, parsed.status, ctx.cfg.corsOrigin);
  }

  const { rawBody, body } = parsed;
  const { requestedModel, resolvedModel } = resolveRequestModel(ctx.cfg, body);
  const stream = body.stream === true;
  const streamOptions = (body.stream_options as { include_usage?: boolean } | undefined) ?? {};
  const includeUsage = streamOptions.include_usage === true;
  const tools = Array.isArray(body.tools) && body.tools.length > 0 ? body.tools : undefined;
  const hasTools = Boolean(tools && body.tool_choice !== "none");
  const messages = Array.isArray(body.messages) ? body.messages : [];

  const formatted = formatOpenAIMessages(messages, {
    tools,
    toolChoice: body.tool_choice,
    responseFormat: body.response_format,
    temperature: typeof body.temperature === "number" ? body.temperature : undefined,
    maxTokens:
      typeof body.max_completion_tokens === "number"
        ? body.max_completion_tokens
        : typeof body.max_tokens === "number"
          ? body.max_tokens
          : undefined,
    stop:
      typeof body.stop === "string" || Array.isArray(body.stop)
        ? (body.stop as string | string[])
        : undefined,
  });

  const started = await startRun(ctx, {
    route: "/v1/chat/completions",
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
    const errObj: Record<string, string> = { message: started.message, type: started.type };
    if (started.type !== "deepai_tool_key_unavailable") errObj.code = started.cls;
    return jsonResponse({ error: errObj }, started.status, ctx.cfg.corsOrigin);
  }
  const { handle } = started;

  const cid = `chatcmpl-${crypto.randomUUID().replace(/-/g, "").slice(0, 16)}`;
  const created = Math.floor(Date.now() / 1000);

  if (stream) {
    const encoder = new TextEncoder();
    const readable = new ReadableStream<Uint8Array>({
      async start(controller) {
        const sendChunk = (obj: unknown) => {
          controller.enqueue(encoder.encode(`data: ${JSON.stringify(obj)}\n\n`));
        };
        const emitParsedEvents = (events: ReturnType<IncrementalToolCallParser["push"]>) => {
          for (const pe of events) {
            if (pe.type === "text" && pe.text) {
              sendChunk({
                id: cid,
                object: "chat.completion.chunk",
                created,
                model: handle.usedModel,
                choices: [{ index: 0, delta: { content: pe.text }, finish_reason: null }],
              });
            } else if (pe.type === "tool_call") {
              sendChunk({
                id: cid,
                object: "chat.completion.chunk",
                created,
                model: handle.usedModel,
                choices: [
                  {
                    index: 0,
                    delta: {
                      tool_calls: [{ index: toolCallIdx, ...pe.call }],
                    },
                    finish_reason: null,
                  },
                ],
              });
              toolCallIdx += 1;
            }
          }
        };

        const parser = hasTools ? new IncrementalToolCallParser() : null;
        const textAcc: string[] = [];
        const reasoningAcc: string[] = [];
        const streamTrace = ctx.cfg.logStreamEvents ? new StreamTrace() : null;
        let toolCallIdx = 0;
        let streamErr: string | null = null;

        try {
          for await (const ev of iterRunEvents(handle)) {
            streamTrace?.record(ev);
            if (ev.type === "thought" && ev.text) {
              reasoningAcc.push(ev.text);
              sendChunk({
                id: cid,
                object: "chat.completion.chunk",
                created,
                model: handle.usedModel,
                choices: [
                  {
                    index: 0,
                    delta: { reasoning_content: ev.text },
                    finish_reason: null,
                  },
                ],
              });
            } else if (ev.type === "delta" && ev.text) {
              textAcc.push(ev.text);
              if (!parser) {
                sendChunk({
                  id: cid,
                  object: "chat.completion.chunk",
                  created,
                  model: handle.usedModel,
                  choices: [{ index: 0, delta: { content: ev.text }, finish_reason: null }],
                });
              } else {
                // Incremental streaming: prose emits immediately; only <tool_call>...</tool_call> is buffered.
                emitParsedEvents(parser.push(ev.text));
              }
            } else if (ev.type === "error") {
              streamErr = ev.error ?? "Stream error";
            }
          }
          if (parser && !streamErr) {
            emitParsedEvents(parser.flush());
          }

          const finishReason = toolCallIdx > 0 ? "tool_calls" : "stop";
          sendChunk({
            id: cid,
            object: "chat.completion.chunk",
            created,
            model: handle.usedModel,
            choices: [{ index: 0, delta: {}, finish_reason: finishReason }],
          });

          const textAll = textAcc.join("");
          const reasoningAll = reasoningAcc.join("");
          const usage = buildUsage(formatted.text, textAll, reasoningAll);
          if (includeUsage) {
            sendChunk({
              id: cid,
              object: "chat.completion.chunk",
              created,
              model: handle.usedModel,
              choices: [],
              usage,
            });
          }
          controller.enqueue(encoder.encode("data: [DONE]\n\n"));

          const toolOutcome = streamErr
            ? "stream_error"
            : !textAll && toolCallIdx === 0
              ? "no_response"
              : toolCallIdx > 0
                ? "emitted"
                : "silent";
          const entry: Record<string, unknown> = {
            route: "/v1/chat/completions",
            kind: "stream_end",
            profile: handle.profile.label,
            model: requestedModel,
            used_model: handle.usedModel,
            fallback_model: handle.usedModel !== resolvedModel ? handle.usedModel : null,
            stream: true,
            tools_offered: formatted.toolNames,
            tool_calls_n: toolCallIdx,
            tool_outcome: toolOutcome,
            finish_reason: finishReason,
            usage,
            attempts: handle.attempts,
            error: streamErr,
            ms: Date.now() - t0,
            status: 200,
            ...(streamTrace ? { stream_trace: streamTrace.snapshot() } : {}),
            ...bodyLogFields(ctx.cfg, rawBody, textAcc.join("")),
          };
          ctx.journal.write(entry);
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

  // Non-streaming path
  const { text: textAll, reasoning: reasoningAll, error: runErr } = await collectRun(handle);
  if (runErr && !textAll) {
    const cls = classifyError(runErr);
    const status = errorClassToHttpStatus(cls);
    ctx.journal.write({
      route: "/v1/chat/completions",
      profile: handle.profile.label,
      model: requestedModel,
      used_model: handle.usedModel,
      attempts: handle.attempts,
      error: runErr,
      error_class: cls,
      ms: Date.now() - t0,
      status,
      ...bodyLogFields(ctx.cfg, rawBody, textAll),
    });
    return jsonResponse(
      { error: { message: runErr, type: cls === "error" ? "orch_bridge_error" : cls, code: cls } },
      status,
      ctx.cfg.corsOrigin,
    );
  }

  const usage = buildUsage(formatted.text, textAll, reasoningAll);
  let msgObj: Record<string, unknown> = { role: "assistant", content: textAll };
  if (reasoningAll) msgObj.reasoning_content = reasoningAll;
  let finishReason = "stop";
  let toolCallsN = 0;

  if (hasTools) {
    const { calls, cleaned } = parseToolCalls(textAll);
    if (calls.length > 0) {
      toolCallsN = calls.length;
      finishReason = "tool_calls";
      msgObj = {
        role: "assistant",
        content: cleaned || null,
        tool_calls: calls,
      };
      if (reasoningAll) msgObj.reasoning_content = reasoningAll;
    }
  }

  const entry: Record<string, unknown> = {
    route: "/v1/chat/completions",
    profile: handle.profile.label,
    model: requestedModel,
    used_model: handle.usedModel,
    fallback_model: handle.usedModel !== resolvedModel ? handle.usedModel : null,
    stream: false,
    tools_offered: formatted.toolNames,
    tool_calls_n: toolCallsN,
    tool_outcome: !textAll && toolCallsN === 0 ? "no_response" : toolCallsN > 0 ? "emitted" : "silent",
    finish_reason: finishReason,
    usage,
    attempts: handle.attempts,
    ms: Date.now() - t0,
    status: 200,
    ...bodyLogFields(ctx.cfg, rawBody, textAll),
  };
  ctx.journal.write(entry);

  return jsonResponse(
    {
      id: cid,
      object: "chat.completion",
      created,
      model: handle.usedModel,
      choices: [{ index: 0, message: msgObj, finish_reason: finishReason }],
      usage,
    },
    200,
    ctx.cfg.corsOrigin,
  );
}
