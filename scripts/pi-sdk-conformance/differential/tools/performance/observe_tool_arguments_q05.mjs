import assert from "node:assert/strict";
import { createServer } from "node:http";
import { hrtime, stdin } from "node:process";
import { createInterface } from "node:readline";
import { once } from "node:events";
import { resolve } from "node:path";
import { pathToFileURL } from "node:url";
import { GCProfiler, getHeapStatistics, setFlagsFromString } from "node:v8";
import { runInNewContext } from "node:vm";
import { zstdDecompressSync } from "node:zlib";
import { reply } from "../tool_arguments_q05_frames.mjs";

const [mode, install] = process.argv.slice(2);
const emit = (value) => console.log(`TOOL_ARGUMENTS_Q05 ${JSON.stringify(value)}`);
const dist = (name) => pathToFileURL(resolve(install, "node_modules/@earendil-works/pi-ai/dist", name)).href;
const reason = (value) => value === "toolUse" ? "tool_use" : value;
const toolFields = ({ id, name, arguments: args, argumentsError }) => {
  assert.equal(argumentsError, undefined);
  return [id, name, args];
};

setFlagsFromString("--expose-gc");
const gc = runInNewContext("gc");

// Same cumulative managed-heap accounting as Pi's memory-helpers.ts:19–32.
async function allocated(run) {
  gc();
  const profiler = new GCProfiler();
  profiler.start();
  const before = getHeapStatistics().used_heap_size;
  const value = await run();
  const after = getHeapStatistics().used_heap_size;
  const { statistics } = profiler.stop();
  const collected = statistics.reduce((sum, { beforeGC, afterGC }) =>
    sum + beforeGC.heapStatistics.usedHeapSize - afterGC.heapStatistics.usedHeapSize, 0);
  return { value, bytes: after - before + collected, net: after - before, collected, collections: statistics.length };
}

function eventFields(event) {
  const index = event.contentIndex;
  switch (event.type) {
    case "start": return ["start"];
    case "thinking_start": return [event.type, index];
    case "thinking_delta": return [event.type, index, event.delta];
    case "thinking_end": return [event.type, index, event.content];
    case "toolcall_start": {
      const { id, name } = event.partial.content[index];
      return ["tool_call_start", index, id, name];
    }
    case "toolcall_delta": return ["tool_call_delta", index, event.delta];
    case "toolcall_end": return ["tool_call_end", index, toolFields(event.toolCall)];
    case "done": return ["done", reason(event.reason)];
    default: throw new Error(`unexpected long tool argument event ${event.type}`);
  }
}

function resultFields(message) {
  const content = message.content.map((block) => {
    if (block.type === "toolCall") return ["tool", toolFields(block)];
    assert.ok(block.type === "thinking" && block.redacted);
    return ["redacted", block.thinkingSignature];
  });
  return { content, reason: reason(message.stopReason), provider: message.provider, model: message.model };
}

const grammar = "start: /(.|\\n)+/";
const schema = (...keys) => ({ type: "object", properties: Object.fromEntries(keys.map(key => [key, { type: "string" }])),
  required: keys, additionalProperties: false });

async function observer({ route, prompt, max_tokens: maxTokens, args, second, slice_chars: sliceChars, mixed_custom: mixed }) {
  const { createModels, createProvider } = await import(dist("index.js"));
  const models = createModels();
  const options = { maxTokens, cacheRetention: "none", transport: route?.transport ?? "sse" };
  const context = { messages: [{ role: "user", content: [{ type: "text", text: prompt }], timestamp: 0 }] };
  if (mixed) context.tools = [
    { name: "write", description: "Fixture structured input", parameters: schema("path", "content") },
    { name: "write_grammar", description: "Fixture grammar input", parameters: schema("source"),
      constrainedSampling: { type: "grammar", variants: { openai_lark: grammar } } },
  ];
  let model;
  let faux;
  let script;
  if (route) {
    assert.ok(route.base.startsWith("http://127.0.0.1:"));
    const api = await import(dist(`api/${route.api}.js`));
    model = { ...route, id: route.model, name: route.model, baseUrl: route.base, reasoning: false,
      input: ["text"], contextWindow: 128000, maxTokens: 4096,
      cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
      ...(mixed && { compat: { supportsOpenAIGrammarTools: true } }) };
    const bedrock = route.family === "bedrock";
    models.setProvider(createProvider({ id: route.provider, models: [model],
      api: { stream: api.stream, streamSimple: api.streamSimple }, auth: { apiKey: {
        name: "Synthetic loopback credentials",
        resolve: async () => ({ auth: bedrock ? {} : { apiKey: route.key } }),
      } } }));
    if (bedrock) options.env = {
      AWS_BEDROCK_FORCE_HTTP1: "1", AWS_ACCESS_KEY_ID: "Q05FIXTUREACCESS",
      AWS_SECRET_ACCESS_KEY: "q05-fixture-secret", AWS_SESSION_TOKEN: "q05-fixture-session",
      AWS_REGION: "us-west-2",
    };
  } else {
    globalThis.fetch = () => { throw new Error("Faux reached the network"); };
    const { fauxProvider, fauxAssistantMessage, fauxToolCall } = await import(dist("providers/faux.js"));
    faux = fauxProvider({ api: "faux:q05-tool-arguments", tokenSize: { min: sliceChars / 4, max: sliceChars / 4 } });
    model = faux.getModel();
    models.setProvider(faux.provider);
    script = (arguments_) => fauxAssistantMessage([fauxToolCall("write", arguments_, { id: "call_1" })],
      { stopReason: "toolUse" });
  }

  return async ({ sample, trace, materialize }) => {
    const texts = second ? [args[sample], second[sample]] : [args[sample]];
    const expected = texts.map(text => JSON.parse(text));
    const expectedDeltas = Math.ceil(texts[0].length / sliceChars)
      + (mixed ? Math.ceil(expected[1].source.length / sliceChars) + 1
        : second ? Math.ceil(texts[1].length / sliceChars) : 0);
    const callsBefore = faux?.state.callCount;
    if (faux) faux.setResponses([script(expected[0])]);
    const events = [];
    const previews = [];
    let retained;
    let deltas = 0;
    let eventCount = 0;
    let viewTools = 0;
    let viewUnits = 0;
    let elapsedNs;
    const consume = async () => {
      const started = hrtime.bigint();
      const stream = models.streamSimple(model, context, options);
      for await (const event of stream) {
        eventCount++;
        if (event.type === "toolcall_delta" && event.delta !== "") {
          deltas++;
          if (materialize) {
            for (const part of event.partial.content) {
              if (part.type !== "toolCall") continue;
              viewTools++;
              viewUnits += part.arguments.content?.length ?? 0;
            }
          }
          if (trace && (deltas === 2 || deltas === Math.floor(expectedDeltas / 2) || deltas === expectedDeltas)) {
            const args = event.partial.content[event.contentIndex].arguments;
            previews.push([deltas, { shape: "object", args }]);
            if (deltas === 2) retained = event;
          }
        }
        if (trace) events.push(eventFields(event));
      }
      const result = await stream.result();
      elapsedNs = Number(hrtime.bigint() - started);
      return result;
    };
    const allocation = trace ? { value: await consume(), bytes: null } : await allocated(consume);
    const { value: result, ...metrics } = allocation;
    assert.equal(deltas, expectedDeltas);
    assert.equal(result.stopReason, "toolUse", result.errorMessage);
    const tools = result.content.filter(part => part.type === "toolCall");
    assert.deepEqual(tools.map(tool => toolFields(tool).slice(1)),
      expected.map((args, index) => [mixed && index === 1 ? "write_grammar" : "write", args]));
    if (faux) {
      assert.equal(faux.state.callCount - callsBefore, 1);
      assert.equal(faux.getPendingResponseCount(), 0);
    }
    return { ...metrics, event_count: eventCount, deltas, elapsed_ns: elapsedNs,
      view: materialize ? { tools: viewTools, units: viewUnits } : null, trace: trace ? {
      events, previews, retained: { shape: "object", args: retained.partial.content[retained.contentIndex].arguments },
      result: resultFields(result),
    } : null };
  };
}

async function peer({ route, args, second, slice_chars: sliceChars, mixed_custom: mixed }) {
  const replies = args.map((raw, index) => reply(route, raw, sliceChars, second?.[index], mixed));
  let next = null;
  let requests = [];
  let peerFailure;
  function record(kind, request, bytes) {
    const names = ["authorization", "api-key", "x-api-key", "x-amz-security-token", "anthropic-version",
      "chatgpt-account-id", "content-encoding"];
    const headers = Object.fromEntries(names.filter((name) => name in request.headers)
      .map((name) => [name, request.headers[name]]));
    const body = JSON.parse(headers["content-encoding"] === "zstd" ? zstdDecompressSync(bytes) : bytes);
    requests.push({ kind, method: request.method, path: request.url, body, headers });
  }
  const server = createServer(async (request, response) => {
    try {
      assert.ok(next?.body, "unexpected HTTP request or fallback");
      const chunks = [];
      for await (const chunk of request) chunks.push(chunk);
      record("http", request, Buffer.concat(chunks));
      response.writeHead(200, next.headers);
      response.end(next.body);
    } catch (error) {
      peerFailure = error;
      response.destroy(error);
      process.exitCode = 1;
    }
  });
  let websocket;
  if (route.transport === "websocket") {
    const { WebSocketServer } = await import(pathToFileURL(resolve(install, "node_modules/ws/wrapper.mjs")));
    websocket = new WebSocketServer({ noServer: true });
    server.on("upgrade", (request, socket, head) => {
      websocket.handleUpgrade(request, socket, head, (ws) => {
        ws.on("error", error => { peerFailure = error; });
        ws.on("message", bytes => {
          try {
            assert.ok(next?.frames && requests.length === 0, "unexpected WebSocket request");
            record("upgrade", request, bytes);
            for (const frame of next.frames) ws.send(frame);
          } catch (error) {
            peerFailure = error;
            ws.terminate();
          }
        });
      });
    });
  }
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  emit({ port: server.address().port });
  return async ({ op, sample }) => {
    switch (op) {
      case "prepare":
        assert.equal(next, null);
        next = replies[sample];
        return { prepared: true };
      case "observed": {
        assert.ok(next);
        if (peerFailure) throw peerFailure;
        const result = requests;
        requests = [];
        next = null;
        return { requests: result };
      }
      case "finish":
        if (websocket) {
          for (const socket of websocket.clients) socket.terminate();
          websocket.close();
        }
        server.close();
        await once(server, "close");
        return { finished: true };
      default: throw new Error(`unknown peer command ${op}`);
    }
  };
}

if (mode === "calibrate") {
  const empty = await allocated(() => 0);
  const traffic = await allocated(async () => {
    let total = 0;
    for (let round = 0; round < 10; round++) {
      const objects = Array.from({ length: 100000 }, (_, index) => ({ index, round }));
      total += objects.at(-1).index;
      await new Promise((done) => setImmediate(done));
    }
    return total;
  });
  assert.equal(traffic.value, 999990);
  assert.ok(traffic.collected > 0 && traffic.bytes > traffic.net && traffic.bytes > empty.bytes);
  emit({ empty, traffic });
} else {
  const lines = createInterface({ input: stdin, crlfDelay: Infinity });
  const input = lines[Symbol.asyncIterator]();
  emit({ ready: true });
  const fixture = JSON.parse((await input.next()).value);
  const run = await (mode === "peer" ? peer(fixture) : observer(fixture));
  if (mode === "observe") emit({ initialized: true });
  for await (const line of input) {
    const command = JSON.parse(line);
    assert.ok(["peer", "observe"].includes(mode));
    if (mode === "observe" && command.op === "finish") emit({ finished: true });
    else emit(await run(command));
    if (command.op === "finish") break;
  }
  lines.close();
}
