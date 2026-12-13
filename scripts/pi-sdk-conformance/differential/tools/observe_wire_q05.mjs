import assert from "node:assert/strict";
import { hrtime } from "node:process";
import { createInterface } from "node:readline";
import { resolve } from "node:path";
import { pathToFileURL } from "node:url";

const [install] = process.argv.slice(2);
const dist = (name) => pathToFileURL(resolve(install, "node_modules/@earendil-works/pi-ai/dist", name)).href;
const { createModels, createProvider } = await import(dist("index.js"));
const lines = createInterface({ input: process.stdin, crlfDelay: Infinity });
const input = lines[Symbol.asyncIterator]();
const { value: firstLine } = await input.next();
const fixture = JSON.parse(firstLine);
const { route } = fixture;
assert.ok(route.base.startsWith(`http${route.http2 ? "s" : ""}://127.0.0.1:`));
const api = await import(dist(`api/${route.api}.js`));
const model = {
  id: route.model, name: route.model, provider: route.provider, api: route.api, baseUrl: route.base,
  reasoning: false, input: ["text"], contextWindow: 128000, maxTokens: 4096,
  cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
};
const bedrock = route.family === "bedrock";
const models = createModels();
models.setProvider(createProvider({
  id: route.provider, models: [model], api: { stream: api.stream, streamSimple: api.streamSimple },
  auth: { apiKey: { name: "Synthetic loopback credentials",
    resolve: async () => ({ auth: bedrock ? {} : { apiKey: route.key } }),
  } },
}));
const env = bedrock ? {
  ...(route.http2 ? {} : { AWS_BEDROCK_FORCE_HTTP1: "1" }), AWS_ACCESS_KEY_ID: "Q05FIXTUREACCESS",
  AWS_SECRET_ACCESS_KEY: "q05-fixture-secret", AWS_SESSION_TOKEN: "q05-fixture-session",
  AWS_REGION: "us-west-2",
} : undefined;
const names = ["start", "text_start", "text_delta", "text_end", "tool_call_start",
  "tool_call_delta", "tool_call_end", "done", "error"];
const kinds = new Map(names.map((name, index) => [name.replace("tool_call_", "toolcall_"), index + 1]));
const reasons = { text: "stop", tools: "tool_use", error: "error", cancel: "aborted" };
const reason = (value) => value === "toolUse" ? "tool_use" : value;
const tool = () => ({
  name: "lookup", description: "Look up a value",
  parameters: { type: "object", properties: { value: { type: "integer" } }, required: ["value"] },
});
const toolFields = ({ id, name, arguments: args }) => [id, name, args];

function eventTrace(event, kind) {
  const name = names[kind - 1];
  switch (name) {
    case "start": return [name];
    case "text_start":
    case "tool_call_start": return [name, event.contentIndex];
    case "text_delta":
    case "tool_call_delta": return [name, event.contentIndex, event.delta];
    case "text_end": return [name, event.contentIndex, event.content];
    case "tool_call_end": return [name, event.contentIndex, toolFields(event.toolCall)];
    case "done":
    case "error": return [name, reason(event.reason)];
    default: throw new Error(`unexpected Q05 event ${event.type}`);
  }
}

function messageTrace(message) {
  const { input, output, cacheRead, cacheWrite, totalTokens, cost } = message.usage;
  return {
    api: message.api, provider: message.provider, model: message.model,
    stop: reason(message.stopReason), raw_stop: message.rawStopReason ?? null,
    response_id: message.responseId ?? null, error: message.errorMessage ?? null,
    content: message.content.map((entry) => {
      if (entry.type === "toolCall") return ["tool_call", toolFields(entry)];
      assert.equal(entry.type, "text");
      return ["text", entry.text];
    }),
    usage: [input, output, cacheRead, cacheWrite, totalTokens ?? null],
    cost: [cost.input, cost.output, cost.cacheRead, cost.cacheWrite, cost.total],
  };
}

function checkResult(message, workload) {
  if (reason(message.stopReason) !== reasons[workload]) throw new Error(JSON.stringify(message));
  if (workload === "tools") {
    assert.equal(message.content.length, 4);
    return;
  }
  const text = workload === "text" ? fixture.text : fixture.first_chunk;
  if (workload === "cancel" && fixture.cancel_on_start) {
    assert.equal(message.content.length, 0);
  } else {
    assert.equal(message.content.length, 1);
    assert.equal(message.content[0].type, "text");
    assert.equal(message.content[0].text, text);
  }
}

async function observe({ workload, trace }) {
  const start = hrtime.bigint();
  const controller = new AbortController();
  const context = {
    messages: [{ role: "user", content: [{ type: "text", text: fixture.prompt }], timestamp: 0 }],
    tools: workload === "tools" ? [tool()] : [],
  };
  const stream = models.streamSimple(model, context, {
    signal: controller.signal, cacheRetention: "none", maxTokens: fixture.max_tokens,
    transport: fixture.transport, maxRetries: 0, env,
  });
  let signature = 0;
  let terminal;
  const events = [];
  for await (const event of stream) {
    const kind = kinds.get(event.type);
    if (kind === undefined || terminal !== undefined) throw new Error(`unexpected event ${event.type}`);
    if (kind === 8 || kind === 9) terminal = reason(event.reason);
    signature = (Math.imul(31, signature) + kind) >>> 0;
    if (trace) events.push(eventTrace(event, kind));
    if (workload === "cancel" && kind === (fixture.cancel_on_start ? 1 : 3)) controller.abort();
  }
  const message = await stream.result();
  assert.equal(terminal, reason(message.stopReason));
  if (!trace) checkResult(message, workload);
  return {
    latency: Number(hrtime.bigint() - start), signature,
    trace: trace && { events, result: messageTrace(message), delivery: "message", eof: true, cause: null },
  };
}

async function run(batch) {
  assert.equal(batch.requests % batch.concurrency, 0);
  const lanes = await Promise.all(Array.from({ length: batch.concurrency }, async () => {
    const samples = [];
    for (let i = 0; i < batch.requests / batch.concurrency; i++) samples.push(await observe(batch));
    return samples;
  }));
  return lanes.flat();
}

const emit = (value) => process.stdout.write(`WIRE_Q05 ${JSON.stringify(value)}\n`);
let batch;
let samples;
emit({ ready: true });
for await (const line of input) {
  const command = JSON.parse(line);
  if (command.op === "finish") {
    emit({ finished: true });
    lines.close();
    break;
  }
  if (command.op === "prepare") {
    assert.ok(batch === undefined && samples === undefined);
    batch = command;
    emit({ prepared: true });
  } else if (command.op === "run") {
    const start = hrtime.bigint();
    samples = await run(batch);
    const wall_ns = Number(hrtime.bigint() - start);
    batch = undefined;
    emit({ wall_ns });
  } else if (command.op === "samples") {
    emit({
      latencies_ns: samples.map((row) => row.latency),
      signatures: samples.map((row) => row.signature),
      traces: samples.flatMap((row) => row.trace ? [row.trace] : []),
    });
    samples = undefined;
  } else throw new Error(`unknown operation ${command.op}`);
}
