#!/usr/bin/env node
/**
 * Shenko <-> pi-ai data-plane bridge (JSONL over stdio, schema v1).
 *
 * Delegates cross-provider wire dialect smoothing and SSE parsing to a real
 * 固定版本的 `@earendil-works/pi-ai` 或配置的模块，并保留 Shenko 的
 * engine telemetry (KV slots via `/metrics`, `/v1/models`, 1Cat diagnostics),
 * request sealing, effort gating, and `ResourceDomain`/`KvPoolState` accounting
 * in Rust.
 *
 * Invariants preserved across the bridge boundary:
 * - Credentials arrive ONLY via `SHENKO_PI_AI_API_KEY` (never argv or stdin JSON).
 * - Automatic HTTP 3xx redirects are disabled (`redirect: "manual"`).
 * - Sealed `native_options` (e.g. `cache_salt`, `kv_transfer_params`,
 *   `prompt_cache_key`) are injected verbatim via `pi-ai`'s `onPayload` hook
 *   after fail-closed collision checking against every envelope/projected key.
 * - Verbatim reasoning deltas (`thinking_delta`) stream as internal
 *   `reasoning_delta` events (#409) without leaking into public text.
 * - Usage obeys Shenko §13.5: raw unsubtracted `input_tokens`, and undeclared
 *   or absent cache counters remain `null` (never coerced to `0`).
 * - Allowlisted `anthropic-ratelimit-*` headers and bounded error bodies are
 *   captured directly from the underlying HTTP response. The successful response
 *   body is read concurrently with its stream for the original terminal receipt.
 */

import { pathToFileURL } from "node:url";
import path from "node:path";

const QUOTA_HEADER_PREFIX = "anthropic-ratelimit-";
const MAX_ERROR_BODY_BYTES = 64 * 1024;
const REJECTION_STATUSES = new Set([400, 401, 403, 404, 405, 406, 413, 415, 422, 429]);
const CORE_RESERVED_KEYS = new Set([
  "model",
  "messages",
  "stream",
  "max_tokens",
  "max_completion_tokens",
  "tools",
  "system",
  "input",
  "contents",
]);

function emit(eventObj) {
  process.stdout.write(`${JSON.stringify(eventObj)}\n`);
}

function deepEqual(a, b) {
  if (a === b) return true;
  if (a === null || b === null || typeof a !== "object" || typeof b !== "object") {
    return false;
  }
  if (Array.isArray(a) !== Array.isArray(b)) return false;
  if (Array.isArray(a)) {
    if (a.length !== b.length) return false;
    for (let i = 0; i < a.length; i += 1) {
      if (!deepEqual(a[i], b[i])) return false;
    }
    return true;
  }
  const keysA = Object.keys(a);
  const keysB = Object.keys(b);
  if (keysA.length !== keysB.length) return false;
  for (const key of keysA) {
    if (!Object.prototype.hasOwnProperty.call(b, key)) return false;
    if (!deepEqual(a[key], b[key])) return false;
  }
  return true;
}

function makeWireError(code, detail) {
  const err = new Error(`${code}: ${detail}`);
  err.shenkoWireError = { code, detail };
  return err;
}

function mergeNativeOptions(payload, nativeOptions) {
  if (!nativeOptions || Object.keys(nativeOptions).length === 0) {
    return payload;
  }
  if (!payload || typeof payload !== "object" || Array.isArray(payload)) {
    return payload;
  }
  const merged = { ...payload };
  for (const [key, value] of Object.entries(nativeOptions)) {
    if (CORE_RESERVED_KEYS.has(key)) {
      throw makeWireError("reserved_native_option", key);
    }
    if (Object.prototype.hasOwnProperty.call(merged, key) && !deepEqual(merged[key], value)) {
      throw makeWireError("reserved_native_option", key);
    }
    merged[key] = value;
  }
  return merged;
}

function extractQuotaHeaders(headers) {
  const out = [];
  if (!headers || typeof headers.forEach !== "function") return out;
  headers.forEach((value, name) => {
    const lower = String(name).toLowerCase();
    if (lower.startsWith(QUOTA_HEADER_PREFIX)) {
      out.push([lower, String(value)]);
    }
  });
  return out;
}

async function readBoundedErrorBody(response) {
  try {
    const clone = response.clone();
    const reader = clone.body?.getReader?.();
    if (!reader) {
      const text = await clone.text();
      return text.length > 0 ? text.slice(0, MAX_ERROR_BODY_BYTES) : null;
    }
    const chunks = [];
    let total = 0;
    while (total < MAX_ERROR_BODY_BYTES) {
      const { value, done } = await reader.read();
      if (done) break;
      if (!value) continue;
      const take = Math.min(value.byteLength, MAX_ERROR_BODY_BYTES - total);
      chunks.push(Buffer.from(value.buffer, value.byteOffset, take));
      total += take;
      if (total >= MAX_ERROR_BODY_BYTES) {
        try {
          await reader.cancel();
        } catch {
          // Ignore cancel errors on already-ending streams.
        }
        break;
      }
    }
    if (total === 0) return null;
    return Buffer.concat(chunks, total).toString("utf8");
  } catch {
    return null;
  }
}

function mapApiProtocol(protocol) {
  switch (protocol) {
    case "openai_completions":
      return "openai-completions";
    case "openai_responses":
      return "openai-responses";
    case "anthropic_messages":
      return "anthropic-messages";
    case "google_generative_ai":
      return "google-generative-ai";
    default:
      return "openai-completions";
  }
}

function mapStopReasonToWire(protocol, stopReason) {
  if (!stopReason || stopReason === "error" || stopReason === "aborted") {
    return "";
  }
  switch (protocol) {
    case "anthropic_messages":
      if (stopReason === "stop") return "end_turn";
      if (stopReason === "length") return "max_tokens";
      if (stopReason === "toolUse") return "tool_use";
      return String(stopReason);
    case "openai_responses":
      if (stopReason === "stop") return "completed";
      if (stopReason === "length") return "max_output_tokens";
      if (stopReason === "toolUse") return "tool_calls";
      return String(stopReason);
    case "google_generative_ai":
      if (stopReason === "stop") return "STOP";
      if (stopReason === "length") return "MAX_TOKENS";
      if (stopReason === "toolUse") return "STOP";
      return String(stopReason);
    case "openai_completions":
    default:
      if (stopReason === "stop") return "stop";
      if (stopReason === "length") return "length";
      if (stopReason === "toolUse") return "tool_calls";
      return String(stopReason);
  }
}

function mapCompatToPiAi(compat) {
  if (!compat || typeof compat !== "object") return undefined;
  const inner = compat.openai_completions || compat.openai_responses || compat.anthropic_messages || compat.google_generative_ai || compat;
  if (!inner || typeof inner !== "object") return undefined;
  const mapped = {};
  const renameMap = {
    supports_store: "supportsStore",
    supports_developer_role: "supportsDeveloperRole",
    supports_reasoning_effort: "supportsReasoningEffort",
    supports_usage_in_streaming: "supportsUsageInStreaming",
    supports_finish_reason: "supportsFinishReason",
    max_tokens_field: "maxTokensField",
    requires_tool_result_name: "requiresToolResultName",
    requires_assistant_after_tool_result: "requiresAssistantAfterToolResult",
    requires_thinking_as_text: "requiresThinkingAsText",
    requires_reasoning_content_on_assistant_messages: "requiresReasoningContentOnAssistantMessages",
    thinking_format: "thinkingFormat",
    thinking_token_budget_field: "thinkingTokenBudgetField",
    supports_thinking_token_budget: "supportsThinkingTokenBudget",
    chat_template_kwargs: "chatTemplateKwargs",
    chat_template_args: "chatTemplateArgs",
    supports_mid_convo_system_messages: "supportsMidConvoSystemMessages",
    supports_strict_mode: "supportsStrictMode",
    zai_tool_stream: "zaiToolStream",
    vllm_priority: "vllmPriority",
    send_session_affinity_headers: "sendSessionAffinityHeaders",
    session_affinity_format: "sessionAffinityFormat",
    thinking_level_map: "thinkingLevelMap",
  };
  for (const [snakeKey, camelKey] of Object.entries(renameMap)) {
    if (inner[snakeKey] !== undefined && inner[snakeKey] !== null) {
      mapped[camelKey] = inner[snakeKey];
    }
  }
  return Object.keys(mapped).length > 0 ? mapped : undefined;
}

function convertPartsToPiAi(parts) {
  const out = [];
  for (const part of parts || []) {
    if (part.type === "text") {
      out.push({ type: "text", text: part.text });
    } else if (part.type === "tool_call") {
      out.push({ type: "toolCall", id: part.id, name: part.name, arguments: part.arguments });
    } else if (part.type === "thinking") {
      out.push({ type: "thinking", thinking: part.text });
    } else if (part.type === "image") {
      out.push({ type: "image", data: part.data_base64, mimeType: part.media_type });
    } else if (part.type === "document") {
      out.push({ type: "text", text: part.source });
    } else if (part.type === "citation") {
      out.push({ type: "text", text: part.text });
    } else if (part.type === "search_result") {
      out.push({ type: "text", text: part.content });
    }
  }
  return out;
}

function convertMessages(messages, model) {
  const now = Date.now();
  const out = [];
  for (const msg of messages || []) {
    const parts = convertPartsToPiAi(msg.parts);
    if (msg.role === "assistant") {
      out.push({
        role: "assistant",
        content: parts.filter((p) => ["text", "thinking", "toolCall"].includes(p.type)),
        api: model.api,
        provider: model.provider,
        model: model.id,
        usage: {
          input: 0,
          output: 0,
          cacheRead: 0,
          cacheWrite: 0,
          totalTokens: 0,
          cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
        },
        stopReason: parts.some((part) => part.type === "toolCall") ? "toolUse" : "stop",
        timestamp: now,
      });
    } else if (msg.role === "tool") {
      for (const result of msg.parts) {
        if (result.type !== "tool_result" || !result.tool_call_id || !result.tool_name) {
          throw makeWireError("invalid_tool_result", "tool result requires its original call ID and name");
        }
        out.push({
          role: "toolResult", toolCallId: result.tool_call_id, toolName: result.tool_name,
          content: [{ type: "text", text: result.content }], isError: result.is_error, timestamp: now,
        });
      }
    } else if (msg.role === "system" || msg.role === "developer") {
      out.push({ role: "system", content: parts.map((p) => p.text).join("\n"), timestamp: now });
    } else {
      const content =
        parts.length === 1 && parts[0].type === "text" ? parts[0].text : parts;
      out.push({
        role: "user",
        content,
        timestamp: now,
      });
    }
  }
  return out;
}

function convertTools(tools) {
  if (!Array.isArray(tools) || tools.length === 0) return undefined;
  const out = [];
  for (const tool of tools) {
    if (!tool || typeof tool !== "object") continue;
    if (tool.type === "function" && tool.function && typeof tool.function === "object") {
      out.push({
        name: tool.function.name,
        description: tool.function.description || "",
        parameters: tool.function.parameters || { type: "object", properties: {} },
      });
    } else if (typeof tool.name === "string") {
      out.push({
        name: tool.name,
        description: tool.description || "",
        parameters: tool.input_schema || tool.parameters || { type: "object", properties: {} },
      });
    }
  }
  return out.length > 0 ? out : undefined;
}

function normalizeUsageForShenko(piUsage, request) {
  if (!piUsage || typeof piUsage !== "object") return null;
  const hasInput = typeof piUsage.input === "number" && Number.isFinite(piUsage.input);
  const hasOutput = typeof piUsage.output === "number" && Number.isFinite(piUsage.output);
  const hasCacheRead =
    typeof piUsage.cacheRead === "number" && Number.isFinite(piUsage.cacheRead);
  const hasCacheWrite =
    typeof piUsage.cacheWrite === "number" && Number.isFinite(piUsage.cacheWrite);

  // pi-ai subtracts `cacheRead` from `prompt_tokens` on OpenAI/Google APIs so
  // `usage.input` is uncached prompt tokens, whereas Shenko §13.5 requires the
  // verbatim unsubtracted input token counter. On Anthropic Messages, the wire
  // itself separates input_tokens from cache_read_input_tokens.
  let inputTokens = null;
  if (hasInput) {
    if (request.api_protocol === "anthropic_messages") {
      inputTokens = Math.max(0, Math.trunc(piUsage.input));
    } else {
      const cached = hasCacheRead ? Math.max(0, Math.trunc(piUsage.cacheRead)) : 0;
      inputTokens = Math.max(0, Math.trunc(piUsage.input)) + cached;
    }
  }
  const outputTokens = hasOutput ? Math.max(0, Math.trunc(piUsage.output)) : null;

  // §13.5 honesty: undeclared cache surfaces stay null, and pi-ai's zero
  // default for absent counters must not fabricate a cache_read claim unless
  // the binding mapped cache_read and the provider reported an explicit value.
  let cacheReadTokens = null;
  if (request.has_cache_read_mapping && hasCacheRead) {
    if (piUsage.cacheRead > 0 || piUsage.cacheReadObserved === true) {
      cacheReadTokens = Math.trunc(piUsage.cacheRead);
    }
  }
  let cacheWriteTokens = null;
  if (request.has_cache_write_mapping && hasCacheWrite) {
    if (piUsage.cacheWrite > 0 || piUsage.cacheWriteObserved === true) {
      cacheWriteTokens = Math.trunc(piUsage.cacheWrite);
    }
  }
  if (
    inputTokens === null &&
    outputTokens === null &&
    cacheReadTokens === null &&
    cacheWriteTokens === null
  ) {
    return null;
  }
  return {
    input_tokens: inputTokens,
    output_tokens: outputTokens,
    cache_read_tokens: cacheReadTokens,
    cache_write_tokens: cacheWriteTokens,
  };
}

// 使用被冻结的协议选择上游驱动和上下文规范化器。桥接测试可以注入相同流接口。
async function loadStream(api) {
  const module = process.env.SHENKO_PI_AI_MODULE || "@earendil-works/pi-ai";
  const entry = module.startsWith("/") || module.startsWith(".")
    ? pathToFileURL(path.resolve(module)).href : import.meta.resolve(module);
  const pi = await import(entry);
  if (typeof pi.normalizeContext === "function" && typeof pi.createModels === "function") {
    const driver = await import(new URL(`./api/${api}.js`, entry));
    return (model, context, options) => driver.stream(model, pi.normalizeContext(context), options);
  }
  const stream = pi.stream ?? pi.streamSimple;
  if (typeof stream !== "function") throw new Error("pi-ai module has no provider stream");
  return stream;
}

async function readStdinAll() {
  const chunks = [];
  for await (const chunk of process.stdin) {
    chunks.push(Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk));
  }
  return Buffer.concat(chunks).toString("utf8").trim();
}

async function main() {
  const rawInput = await readStdinAll();
  if (!rawInput) {
    throw new Error("empty bridge request on stdin");
  }
  const request = JSON.parse(rawInput);
  if (request.schema_version !== 1) {
    throw new Error(`unsupported bridge schema_version: ${request.schema_version}`);
  }

  const apiKey = process.env.SHENKO_PI_AI_API_KEY || undefined;
  const api = mapApiProtocol(request.api_protocol);
  const invokeStream = await loadStream(api);

  let onPayloadCalled = false;
  let lastRatelimitHeaders = [];
  let lastHttpFailure = null;
  let rawResponseBody;
  let wireErrorCaptured = null;

  const originalFetch = globalThis.fetch;
  globalThis.fetch = async (input, init = {}) => {
    const nextInit = { ...init, redirect: "manual" };
    const headers = new Headers(input instanceof Request ? input.headers : undefined);
    new Headers(nextInit.headers).forEach((value, key) => headers.set(key, value));
    if (request.auth_method === "none") {
      headers.delete("authorization");
      headers.delete("x-api-key");
    } else if (request.auth_method === "api_key_header" && apiKey) {
      const headerName = request.auth_header || "x-api-key";
      headers.set(headerName, apiKey);
      if (headerName.toLowerCase() !== "authorization") {
        headers.delete("authorization");
      }
    }
    if (request.api_protocol === "anthropic_messages" && request.api_version) {
      headers.set("anthropic-version", request.api_version);
    }
    nextInit.headers = headers;

    // Fallback native_options enforcement when a pi-ai provider driver does
    // not invoke onPayload directly: keeps reserved-key rejection and KV
    // residency passthrough intact without double-mutating payloads.
    if (
      !onPayloadCalled &&
      request.native_options &&
      Object.keys(request.native_options).length > 0 &&
      typeof nextInit.body === "string"
    ) {
      let parsedBody = null;
      try {
        parsedBody = JSON.parse(nextInit.body);
      } catch {
        parsedBody = null;
      }
      if (parsedBody && typeof parsedBody === "object" && !Array.isArray(parsedBody)) {
        try {
          nextInit.body = JSON.stringify(mergeNativeOptions(parsedBody, request.native_options));
        } catch (err) {
          if (err?.shenkoWireError) {
            wireErrorCaptured = err.shenkoWireError;
          }
          throw err;
        }
      }
    }

    const response = await originalFetch(input, nextInit);
    const quotaHeaders = extractQuotaHeaders(response.headers);
    if (quotaHeaders.length > 0) {
      lastRatelimitHeaders = quotaHeaders;
    }
    if (response.ok) {
      rawResponseBody = response.clone().text();
      rawResponseBody.catch(() => {});
    } else {
      const rawBody = await readBoundedErrorBody(response);
      lastHttpFailure = {
        http_status: response.status,
        raw_body: rawBody,
        ratelimit_headers: quotaHeaders,
      };
    }
    return response;
  };

  const modelHeaders = {};
  if (request.api_protocol === "anthropic_messages" && request.api_version) {
    modelHeaders["anthropic-version"] = request.api_version;
  }
  if (request.auth_method === "api_key_header" && apiKey) {
    modelHeaders[request.auth_header || "x-api-key"] = apiKey;
  }

  const mappedCompat = mapCompatToPiAi(request.compat);
  const model = {
    id: request.model,
    name: request.model,
    api,
    provider: request.backend_family || "openai-compatible",
    baseUrl: api.startsWith("openai-") && !request.base_url.endsWith("/v1")
      ? `${request.base_url}/v1` : request.base_url,
    reasoning: Boolean(
      mappedCompat?.supportsReasoningEffort || mappedCompat?.thinkingFormat
    ),
    input: ["text", "image"],
    cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
    contextWindow: request.max_tokens || 8192,
    maxTokens: request.max_tokens || 8192,
    ...(Object.keys(modelHeaders).length > 0 ? { headers: modelHeaders } : {}),
    ...(mappedCompat ? { compat: mappedCompat } : {}),
  };

  const tools = convertTools(request.tools);
  const context = {
    systemPrompt: request.system_prompt || undefined,
    messages: convertMessages(request.messages, model),
    ...(tools ? { tools } : {}),
  };

  const options = {
    // OpenAI SDK 在构造客户端时要求一个值。无鉴权绑定在 fetch 处移除整个请求头。
    apiKey: apiKey ?? (request.auth_method === "none" ? "unused" : undefined),
    maxRetries: 0,
    fetch: globalThis.fetch,
    maxTokens: request.max_tokens ?? undefined,
    headers: Object.keys(modelHeaders).length > 0 ? modelHeaders : undefined,
    onPayload: (payload) => {
      onPayloadCalled = true;
      if (request.max_tokens == null && api.startsWith("openai-")) {
        delete payload.max_tokens;
        delete payload.max_completion_tokens;
        delete payload.max_output_tokens;
      }
      try {
        return mergeNativeOptions(payload, request.native_options);
      } catch (err) {
        if (err?.shenkoWireError) {
          wireErrorCaptured = err.shenkoWireError;
        }
        throw err;
      }
    },
  };

  let finalMessage = null;
  let errorEvent = null;
  let accumulatedText = "";
  let accumulatedReasoning = "";
  const activeToolCalls = new Map();

  try {
    const stream = await invokeStream(model, context, options);
    for await (const event of stream) {
      if (!event || typeof event !== "object") continue;
      switch (event.type) {
        case "text_delta":
          if (typeof event.delta === "string" && event.delta.length > 0) {
            accumulatedText += event.delta;
            emit({ event: "text_delta", text: event.delta });
          }
          break;
        case "thinking_delta":
          if (typeof event.delta === "string" && event.delta.length > 0) {
            accumulatedReasoning += event.delta;
            emit({ event: "reasoning_delta", text: event.delta });
          }
          break;
        case "toolcall_start":
        case "toolcall_delta":
        case "toolcall_end": {
          const idx = event.contentIndex;
          if (!Number.isSafeInteger(idx) || idx < 0) throw new Error("pi-ai tool call without contentIndex");
          const block = event.toolCall ?? event.partial?.content?.[idx];
          const call = activeToolCalls.get(idx) ?? { id: "", name: "", arguments: "" };
          if ((call.id && block?.id && call.id !== block.id) || (call.name && block?.name && call.name !== block.name)) {
            throw new Error("pi-ai changed the identity of an active tool call");
          }
          if ((block?.id && !call.id) || (block?.name && !call.name)) {
            call.id ||= block.id ?? "";
            call.name ||= block.name ?? "";
            emit({ event: "tool_use_start", index: idx, id: call.id, name: call.name });
          }
          if (event.type === "toolcall_delta" && event.delta) {
            call.arguments += event.delta;
            emit({ event: "tool_use_delta", index: idx, partial_json: event.delta });
          }
          if (event.type === "toolcall_end") emit({ event: "tool_use_stop", index: idx });
          activeToolCalls.set(idx, call);
          break;
        }
        case "done":
          finalMessage = event.message || null;
          break;
        case "error":
          errorEvent = event;
          break;
        default:
          break;
      }
    }
    if (!finalMessage && !errorEvent && typeof stream?.result === "function") {
      const result = await stream.result();
      if (result?.stopReason === "error" || result?.stopReason === "aborted") {
        errorEvent = { type: "error", reason: result.stopReason, error: result };
      } else {
        finalMessage = result;
      }
    }
  } catch (err) {
    if (wireErrorCaptured || err?.shenkoWireError) {
      const wire = wireErrorCaptured || err.shenkoWireError;
      emit({ event: "wire_error", code: wire.code, detail: wire.detail });
      return;
    }
    if (lastHttpFailure) {
      emitHttpFailure(lastHttpFailure);
      return;
    }
    throw err;
  }

  if (wireErrorCaptured) {
    emit({
      event: "wire_error",
      code: wireErrorCaptured.code,
      detail: wireErrorCaptured.detail,
    });
    return;
  }

  if (errorEvent) {
    if (lastHttpFailure) {
      emitHttpFailure(lastHttpFailure);
      return;
    }
    const detail =
      errorEvent.error?.errorMessage ||
      errorEvent.message ||
      errorEvent.reason ||
      "pi-ai stream ended with error";
    process.stderr.write(`pi-ai stream error: ${detail}\n`);
    process.exitCode = 1;
    return;
  }

  if (!finalMessage) {
    if (lastHttpFailure) {
      emitHttpFailure(lastHttpFailure);
      return;
    }
    process.stderr.write("pi-ai stream closed without terminal done message\n");
    process.exitCode = 1;
    return;
  }

  const finalBlocks = Array.isArray(finalMessage.content) ? finalMessage.content : [];
  if (!accumulatedText) {
    accumulatedText = finalBlocks
      .filter((b) => b && b.type === "text" && typeof b.text === "string")
      .map((b) => b.text)
      .join("");
  }
  if (!accumulatedReasoning) {
    accumulatedReasoning = finalBlocks
      .filter((b) => b && b.type === "thinking" && typeof b.thinking === "string")
      .map((b) => b.thinking)
      .join("");
  }

  const usage = normalizeUsageForShenko(finalMessage.usage, request);
  if (usage) {
    emit({ event: "usage", usage });
  }

  const wireStopReason = mapStopReasonToWire(request.api_protocol, finalMessage.stopReason);
  emit({
    event: "done",
    stop_reason: wireStopReason,
    content: accumulatedText,
    reasoning: accumulatedReasoning.length > 0 ? accumulatedReasoning : null,
    usage,
    // 以 SDK 终局确定成员和身份，保留参数原字节供主体执行前严格校验。
    tool_calls: finalBlocks.flatMap((block, index) => block.type === "toolCall" ? [{
      id: block.id, name: block.name,
      arguments: activeToolCalls.get(index)?.arguments || JSON.stringify(block.arguments),
    }] : []),
    raw_response: rawResponseBody ? await rawResponseBody : JSON.stringify(finalMessage),
    ratelimit_headers: lastRatelimitHeaders,
    citations: [],
  });
}

function emitHttpFailure(failure) {
  if (REJECTION_STATUSES.has(failure.http_status)) {
    emit({
      event: "http_rejection",
      http_status: failure.http_status,
      raw_body: failure.raw_body,
      ratelimit_headers: failure.ratelimit_headers || [],
    });
  } else {
    emit({
      event: "http_error",
      http_status: failure.http_status,
      raw_body: failure.raw_body,
    });
  }
}

main().catch((err) => {
  process.stderr.write(`${err?.stack || err?.message || String(err)}\n`);
  process.exitCode = 1;
});
