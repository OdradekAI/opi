import { crc32 } from "node:zlib";

const error = "Q05 controlled stream failure";
const q05Calls = Array.from({ length: 4 }, (_, value) => {
  const parts = ['{"value":', `${value}}`];
  return { value, parts, args: parts.join(""), id: `fixture0${value + 1}`, name: "lookup" };
});
const usage = { input_tokens: 10, output_tokens: 5, total_tokens: 15 };

function chat(route, chunks, workload, calls, responseId) {
  const mistral = route.api === "mistral-conversations";
  const tokenUsage = { prompt_tokens: 10, completion_tokens: 5, total_tokens: 15 };
  const frame = (delta, finish_reason = null, counts) => ({
    id: responseId, object: "chat.completion.chunk", model: route.model,
    choices: [{ index: 0, delta, finish_reason }],
    ...(counts && { usage: counts }),
  });
  if (workload === "tools") {
    const frames = calls.flatMap(({ value, id, name, parts }) => [
      frame({ tool_calls: [{ index: value, id, type: "function", function: { name, arguments: parts[0] } }] }),
      frame({ tool_calls: [{ index: value, function: { arguments: parts[1] } }] }),
    ]);
    return [...frames, frame({}, "tool_calls", tokenUsage), "[DONE]"];
  }
  const frames = chunks.map((content, index) => frame(
    { ...(index === 0 && { role: "assistant" }), content },
    null, mistral && { prompt_tokens: 10, completion_tokens: 1, total_tokens: 11 },
  ));
  if (workload === "error") frames.push(mistral ? "{invalid " : { error: { type: "server_error", message: error } });
  if (workload === "text") frames.push(frame({}, "stop", tokenUsage), "[DONE]");
  return frames;
}

function responses(route, chunks, workload, calls, responseId) {
  const frame = (type, fields) => ({ type, ...fields });
  const response = { id: responseId, model: route.model, output: [] };
  const output = [];
  const frames = [frame("response.created", { response: { ...response, status: "in_progress" } })];
  if (workload === "tools") {
    for (const { value, id, name, parts, args } of calls) {
      const item = { type: "function_call", id: `fc_${id}`, call_id: id, name, arguments: "" };
      const at = { output_index: value };
      frames.push(frame("response.output_item.added", { ...at, item }));
      for (const delta of parts) {
        frames.push(frame("response.function_call_arguments.delta", { ...at, item_id: item.id, delta }));
      }
      const done = { ...item, arguments: args };
      frames.push(frame("response.output_item.done", { ...at, item: done }));
      output.push(done);
    }
  } else {
    const item = { id: "msg_q05", type: "message", role: "assistant", status: "in_progress", content: [] };
    const at = { output_index: 0, content_index: 0, item_id: item.id };
    frames.push(frame("response.output_item.added", { output_index: 0, item }));
    frames.push(frame("response.content_part.added", { ...at, part: { type: "output_text", text: "", annotations: [] } }));
    for (const delta of chunks) frames.push(frame("response.output_text.delta", { ...at, delta }));
    if (workload === "text") {
      const done = { ...item, status: "completed", content: [{ type: "output_text", text: chunks.join(""), annotations: [] }] };
      frames.push(frame("response.output_item.done", { output_index: 0, item: done }));
      output.push(done);
    }
  }
  if (workload === "error") frames.push(frame("response.failed", {
    response: { ...response, status: "failed", error: { code: "server_error", message: error } },
  }));
  if (["text", "tools"].includes(workload)) {
    frames.push(frame("response.completed", { response: { ...response, status: "completed", output, usage } }));
  }
  return frames;
}

function anthropic(route, chunks, workload, calls, responseId) {
  const frames = [{
    type: "message_start",
    message: { id: responseId, type: "message", role: "assistant", model: route.model, content: [],
      usage: { input_tokens: 10, output_tokens: 0 }, stop_reason: null, stop_sequence: null },
  }];
  if (workload === "tools") {
    for (const { value: index, id, name, parts } of calls) {
      frames.push({ type: "content_block_start", index, content_block: { type: "tool_use", id, name, input: {} } });
      for (const partial_json of parts) {
        frames.push({ type: "content_block_delta", index, delta: { type: "input_json_delta", partial_json } });
      }
      frames.push({ type: "content_block_stop", index });
    }
  } else {
    frames.push({ type: "content_block_start", index: 0, content_block: { type: "text", text: "" } });
    for (const text of chunks) {
      frames.push({ type: "content_block_delta", index: 0, delta: { type: "text_delta", text } });
    }
    if (workload === "text") frames.push({ type: "content_block_stop", index: 0 });
  }
  if (workload === "error") frames.push({ type: "error", error: { type: "overloaded_error", message: error } });
  if (["text", "tools"].includes(workload)) {
    frames.push({ type: "message_delta", delta: { stop_reason: workload === "tools" ? "tool_use" : "end_turn",
      stop_sequence: null }, usage: { output_tokens: 5 } }, { type: "message_stop" });
  }
  return frames;
}

function google(_route, chunks, workload, calls, responseId) {
  const frame = (parts, done = false) => ({
    responseId,
    candidates: [{ index: 0, ...(parts.length && { content: { role: "model", parts } }), ...(done && { finishReason: "STOP" }) }],
    ...(done && { usageMetadata: { promptTokenCount: 10, candidatesTokenCount: 5, totalTokenCount: 15 } }),
  });
  if (workload === "tools") {
    return [frame(calls.map(({ id, name, args }) => ({ functionCall: { id, name, args: JSON.parse(args) } })), true)];
  }
  const frames = chunks.map((text) => frame([{ text }]));
  if (workload === "error") frames.push("{invalid ");
  if (workload === "text") frames.push(frame([], true));
  return frames;
}

function pi(_route, chunks, workload, calls, responseId) {
  const usage = { input: 10, output: 5, cacheRead: 0, cacheWrite: 0, totalTokens: 15,
    cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 } };
  const frames = [{ type: "start" }];
  if (workload === "cancel") return frames;
  if (workload === "tools") {
    for (const { value: contentIndex, id, name, args, parts } of calls) {
      frames.push({ type: "toolcall_start", contentIndex, id, toolName: name });
      for (const delta of parts) frames.push({ type: "toolcall_delta", contentIndex, delta });
      frames.push({ type: "toolcall_end", contentIndex, toolCall: { type: "toolCall", id, name, arguments: JSON.parse(args) } });
    }
  } else {
    frames.push({ type: "text_start", contentIndex: 0 });
    for (const delta of chunks) frames.push({ type: "text_delta", contentIndex: 0, delta });
    frames.push({ type: "text_end", contentIndex: 0, content: chunks.join("") });
  }
  if (workload === "error") {
    frames.push({ type: "error", reason: "error", errorMessage: error, responseId, usage });
  } else {
    frames.push({ type: "done", reason: workload === "tools" ? "toolUse" : "stop", responseId, usage });
  }
  return frames;
}

// Smithy AWS event-stream framing used by the Rust and Pi Bedrock readers.
export function awsFrame(type, value, exception = false) {
  const headers = Buffer.concat(Object.entries({
    ":message-type": exception ? "exception" : "event",
    [exception ? ":exception-type" : ":event-type"]: type,
    ":content-type": "application/json",
  }).flatMap(([key, value]) => [Buffer.from([key.length]), Buffer.from(key),
    Buffer.from([7, 0, value.length]), Buffer.from(value)]));
  const payload = Buffer.from(JSON.stringify(value));
  const frame = Buffer.alloc(16 + headers.length + payload.length);
  frame.writeUInt32BE(frame.length, 0);
  frame.writeUInt32BE(headers.length, 4);
  frame.writeUInt32BE(crc32(frame.subarray(0, 8)), 8);
  headers.copy(frame, 12);
  payload.copy(frame, 12 + headers.length);
  frame.writeUInt32BE(crc32(frame.subarray(0, -4)), frame.length - 4);
  return frame;
}

function bedrock(_route, chunks, workload, calls) {
  const frames = [awsFrame("messageStart", { role: "assistant" })];
  if (workload === "tools") {
    for (const { value: contentBlockIndex, id: toolUseId, name, parts } of calls) {
      frames.push(awsFrame("contentBlockStart", { contentBlockIndex, start: { toolUse: { toolUseId, name } } }));
      for (const input of parts) {
        frames.push(awsFrame("contentBlockDelta", { contentBlockIndex, delta: { toolUse: { input } } }));
      }
      frames.push(awsFrame("contentBlockStop", { contentBlockIndex }));
    }
  } else {
    for (const text of chunks) frames.push(awsFrame("contentBlockDelta", { contentBlockIndex: 0, delta: { text } }));
    if (workload === "text") frames.push(awsFrame("contentBlockStop", { contentBlockIndex: 0 }));
  }
  if (workload === "error") {
    frames.push(awsFrame("modelStreamErrorException", { message: error, originalStatusCode: 424 }, true));
  }
  if (["text", "tools"].includes(workload)) {
    frames.push(awsFrame("messageStop", { stopReason: workload === "tools" ? "tool_use" : "end_turn" }));
    frames.push(awsFrame("metadata", { usage: { inputTokens: 10, outputTokens: 5, totalTokens: 15 }, metrics: { latencyMs: 8 } }));
  }
  return frames;
}

export function responseFrames(route, chunks, workload, { calls = q05Calls, responseId = "q05_response" } = {}) {
  const family = route.family;
  const frames = { chat, responses, anthropic, google, pi, bedrock }[family](route, chunks, workload, calls, responseId);
  if (family === "bedrock") {
    return { body: Buffer.concat(frames), contentType: "application/vnd.amazon.eventstream",
      headers: { "x-amzn-requestid": responseId } };
  }
  const ws = frames.map((frame) => typeof frame === "string" ? frame : JSON.stringify(frame));
  const named = family === "anthropic" || family === "responses";
  const body = frames.map((frame, index) => `${named ? `event: ${frame.type}\n` : ""}data: ${ws[index]}\n\n`).join("");
  return { body, ws, contentType: "text/event-stream", headers: {} };
}
