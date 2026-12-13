// Pi ef4a1cf packages/ai/test/{streaming-tool-arguments,bedrock-stream-state}.test.ts.
// Deliver the same argument frames to both public SDKs via a loopback peer.
import { crc32 } from "node:zlib";

function* chat(route, parts) {
  const base = { id: "chat_1", object: "chat.completion.chunk", created: 1, model: route.model };
  const calls = (fields) => ({ ...base, choices: [{ index: 0, delta: { tool_calls: [{ index: 0, ...fields }] } }] });
  yield calls({ id: "call_1", type: "function", function: { name: "write", arguments: "" } });
  for (const delta of parts) {
    yield calls({ ...(route.family === "mistral" && { id: "call_1" }), function: { arguments: delta } });
  }
  yield { ...base, choices: [{ index: 0, delta: {}, finish_reason: "tool_calls" }],
    usage: { prompt_tokens: 1, completion_tokens: 1, total_tokens: 2 } };
  yield "[DONE]";
}

function* anthropic(route, parts) {
  yield { type: "message_start", message: { id: "msg_1", type: "message", role: "assistant",
    model: route.model, content: [], usage: { input_tokens: 1, output_tokens: 1 } } };
  yield { type: "content_block_start", index: 0,
    content_block: { type: "tool_use", id: "toolu_1", name: "write", input: {} } };
  for (const partial_json of parts) {
    yield { type: "content_block_delta", index: 0, delta: { type: "input_json_delta", partial_json } };
  }
  yield { type: "content_block_stop", index: 0 };
  yield { type: "message_delta", delta: { stop_reason: "tool_use" }, usage: { output_tokens: 10 } };
  yield { type: "message_stop" };
}

function* responses(route, parts, raw) {
  const response = { id: "resp_1", model: route.model, output: [] };
  yield { type: "response.created", response: { ...response, status: "in_progress" } };
  const item = { type: "function_call", id: "fc_1", call_id: "call_1", name: "write", arguments: "", status: "in_progress" };
  yield { type: "response.output_item.added", output_index: 0, sequence_number: 0, item };
  for (const delta of parts) {
    yield { type: "response.function_call_arguments.delta", output_index: 0, item_id: "fc_1", sequence_number: 0, delta };
  }
  yield { type: "response.function_call_arguments.done", output_index: 0, item_id: "fc_1", sequence_number: 0, arguments: raw };
  yield { type: "response.output_item.done", output_index: 0, sequence_number: 0,
    item: { ...item, arguments: raw, status: "completed" } };
  yield { type: "response.completed", sequence_number: 0, response: { ...response, status: "completed",
    usage: { input_tokens: 1, output_tokens: 1, total_tokens: 2 } } };
}

function* pi(_route, parts, raw) {
  yield { type: "start" };
  yield { type: "toolcall_start", contentIndex: 0, id: "call_1", toolName: "write" };
  for (const delta of parts) yield { type: "toolcall_delta", contentIndex: 0, delta };
  yield { type: "toolcall_end", contentIndex: 0,
    toolCall: { type: "toolCall", id: "call_1", name: "write",
      ...(typeof raw === "string" ? { arguments: JSON.parse(raw) } : raw) } };
  yield { type: "done", reason: "toolUse", usage: { input: 1, output: 1, cacheRead: 0, cacheWrite: 0,
    totalTokens: 2, cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 } } };
}

function bedrockFrame(type, value) {
  const headers = Buffer.concat(Object.entries({
    ":message-type": "event", ":event-type": type, ":content-type": "application/json",
  }).flatMap(([key, value]) => [Buffer.from([key.length]), Buffer.from(key),
    Buffer.from([7, 0, value.length]), Buffer.from(value)]));
  const payload = Buffer.from(JSON.stringify(value));
  const frame = Buffer.alloc(16 + headers.length + payload.length);
  frame.writeUInt32BE(frame.length);
  frame.writeUInt32BE(headers.length, 4);
  frame.writeUInt32BE(crc32(frame.subarray(0, 8)), 8);
  headers.copy(frame, 12);
  payload.copy(frame, 12 + headers.length);
  frame.writeUInt32BE(crc32(frame.subarray(0, -4)), frame.length - 4);
  return frame;
}

function* bedrock(_route, parts) {
  yield ["messageStart", { role: "assistant" }];
  for (const redactedContent of ["AQI=", "Aw=="]) {
    yield ["contentBlockDelta", { contentBlockIndex: 0, delta: { reasoningContent: { redactedContent } } }];
  }
  yield ["contentBlockStop", { contentBlockIndex: 0 }];
  yield ["contentBlockStart", { contentBlockIndex: 1,
    start: { toolUse: { toolUseId: "tool_1", name: "write" } } }];
  for (const input of parts) {
    yield ["contentBlockDelta", { contentBlockIndex: 1, delta: { toolUse: { input } } }];
  }
  yield ["contentBlockStop", { contentBlockIndex: 1 }];
  yield ["messageStop", { stopReason: "tool_use" }];
}

export function toolArgumentFrames(route, parts, raw) {
  return Array.from({ chat, mistral: chat, anthropic, responses, pi, bedrock }[route.family](route, parts, raw));
}

function* customResponses(parts) {
  const item = { type: "custom_tool_call", id: "ctc_2", call_id: "call_2", name: "write_grammar",
    input: "", status: "in_progress" };
  const event = (type, value) => ({ type: `response.${type}`, output_index: 1, sequence_number: 0, ...value });
  yield event("output_item.added", { item });
  for (const delta of parts) yield event("custom_tool_call_input.delta", { item_id: item.id, delta });
  const input = parts.join("");
  yield event("custom_tool_call_input.done", { item_id: item.id, input });
  yield event("output_item.done", { item: { ...item, status: "completed", input } });
}

export function interleavedResponses(route, first, second, custom = false) {
  const output = [];
  const a = toolArgumentFrames(route, first, first.join(""));
  const b = custom ? Array.from(customResponses(second)) : toolArgumentFrames(route, second, second.join("")).slice(1, -1).map((frame) => ({
    ...frame, output_index: 1, ...(frame.item_id && { item_id: "fc_2" }),
    ...(frame.item && { item: { ...frame.item, id: "fc_2", call_id: "call_2" } }),
  }));
  output.push(a[0], a[1], b[0]);
  for (let index = 0; index < Math.max(first.length, second.length); index++) {
    if (index < first.length) output.push(a[index + 2]);
    if (index < second.length) output.push(b[index + 1]);
  }
  output.push(...b.slice(-2), ...a.slice(-3));
  return output;
}

export function encodeArgumentFrame(route, frame) {
  if (route.family === "bedrock") return bedrockFrame(...frame);
  const named = route.family === "anthropic" || route.family === "responses";
  const data = typeof frame === "string" ? frame : JSON.stringify(frame);
  return `${named ? `event: ${frame.type}\n` : ""}data: ${data}\n\n`;
}

export function reply(route, raw, sliceChars, second, custom = false) {
  const parts = (text) => {
    const result = [];
    for (let offset = 0; offset < text.length; offset += sliceChars) result.push(text.slice(offset, offset + sliceChars));
    return result;
  };
  const events = second === undefined
    ? toolArgumentFrames(route, parts(raw), raw)
    : interleavedResponses(route, parts(raw), parts(custom ? JSON.parse(second).source : second), custom);
  if (route.transport === "websocket") return { frames: events.map(event => JSON.stringify(event)) };
  const frames = events.map((frame) => encodeArgumentFrame(route, frame));
  if (route.family === "bedrock") {
    return { body: Buffer.concat(frames), headers: {
      "content-type": "application/vnd.amazon.eventstream", "x-amzn-requestid": "q05-long-tool",
    } };
  }
  return {
    headers: { "content-type": "text/event-stream" },
    body: frames.join(""),
  };
}
