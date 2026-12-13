import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { once } from "node:events";
import { readFile } from "node:fs/promises";
import { createServer } from "node:http";
import { resolve } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath, pathToFileURL } from "node:url";

const [install, wireBinary, agentBinary] = process.argv.slice(2);
assert.ok(install && wireBinary && agentBinary, "expected Pi install, Rust wire binary, and Rust Agent binary");
const revision = "ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe";
const packageHashes = {
  "pi-agent-core": "cf6fea7baf3526d8ea47d8538cd596be5b49d82e46ce9f7228b815230ffdcfd0",
  "pi-ai": "192c407bd69c06358c68519aa6290adc8362b132bee9117480c7604456d5073b",
};
const sha256 = (bytes) => createHash("sha256").update(bytes).digest("hex");
async function load(name) {
  const archive = await readFile(resolve(install, "earendil-works-" + name + "-1.6.1.tgz"));
  assert.equal(sha256(archive), packageHashes[name], name + " release digest");
  const root = resolve(install, "node_modules", "@earendil-works", name);
  const metadata = JSON.parse(await readFile(resolve(root, "package.json")));
  assert.equal(metadata.version, "1.6.1");
  return import(pathToFileURL(resolve(root, metadata.exports["."].import)).href);
}
const [{ Agent, streamProxy }, { normalizeContext }] = await Promise.all([load("pi-agent-core"), load("pi-ai")]);
const file = (name) => fileURLToPath(new URL(name, import.meta.url));
const model = JSON.parse(await readFile(file("model.json")));
const options = JSON.parse(await readFile(file("options.json")));
const context = normalizeContext({
  systemPrompt: "Fixture system",
  messages: [{ role: "user", content: "stream test", timestamp: 1 }],
});
const usage = {
  input: 10, output: 7, cacheRead: 2, cacheWrite: 1, cacheWrite1h: 1, reasoning: 2, totalTokens: 20,
  cost: { input: 0.1, output: 0.07, cacheRead: 0.02, cacheWrite: 0.01, total: 0.25, totalFromProvider: true },
};
const frame = (type, fields = {}) => "data: " + JSON.stringify({ type, ...fields });
const textFrames = [
  frame("text_start", { contentIndex: 0 }),
  frame("text_delta", { contentIndex: 0, delta: "雪" }),
  frame("text_end", { contentIndex: 0, contentSignature: "text-signature" }),
];
const body = [
  ...textFrames,
  frame("thinking_start", { contentIndex: 1 }),
  frame("thinking_delta", { contentIndex: 1, delta: "thought" }),
  frame("thinking_end", { contentIndex: 1, contentSignature: "thinking-signature" }),
  frame("toolcall_start", { contentIndex: 2, id: "call-fixture", toolName: "lookup" }),
  frame("toolcall_delta", { contentIndex: 2, delta: '{"value":"pre' }),
  frame("toolcall_end", {
    contentIndex: 2,
    toolCall: {
      type: "toolCall", id: "call-fixture", name: "lookup", arguments: {},
      namespace: "dynamic_tools", argumentsError: "invalid fixture args", thoughtSignature: "tool-signature",
    },
  }),
  frame("done", { reason: "toolUse", usage, providerThinkingLevel: "high" }),
].join("\r\n\r\n");
const forbidden = "fixture forbidden with private payload";

const requests = [];
const peerErrors = [];
let current;
const server = createServer(async (req, res) => {
  const active = current;
  try {
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    requests.push({
      client: active.client, scenario: active.scenario, method: req.method, path: req.url,
      authenticated: req.headers.authorization === "Bearer fixture-token",
      contentType: req.headers["content-type"], body: JSON.parse(Buffer.concat(chunks)),
    });
    if (["http_forbidden", "agent_forbidden"].includes(active.scenario)) {
      res.writeHead(403, { "content-type": "application/json" });
      res.end(JSON.stringify({ error: forbidden }));
      return;
    }
    res.writeHead(200, { "content-type": "text/event-stream" });
    res.write(frame("start") + "\r\n\r\n");
    if (cancellation(active.scenario)) {
      res.once("close", () => active.closed.resolve(!res.writableEnded));
      return;
    }
    if (active.scenario === "eof_missing_terminal") {
      res.end(textFrames.slice(0, 2).join("\r\n\r\n"));
      return;
    }
    if (active.scenario === "agent_text") {
      res.write(textFrames.slice(0, 2).join("\r\n\r\n") + "\r\n\r\n");
      await active.firstText.promise;
      res.end(textFrames[2] + "\r\n\r\n" + frame("done", { reason: "stop", usage }));
      return;
    }
    if (active.scenario === "agent_continue") {
      res.end([...textFrames, frame("done", { reason: "stop", usage })].join("\r\n\r\n"));
      return;
    }
    const bytes = Buffer.from(body);
    const split = bytes.indexOf(Buffer.from("雪")) + 1;
    res.write(bytes.subarray(0, split));
    await delay(10);
    // The final terminal frame has no newline.
    res.end(bytes.subarray(split));
  } catch (error) {
    peerErrors.push(String(error));
    res.destroy();
  }
});
server.listen(0, "127.0.0.1");
await once(server, "listening");
const proxyUrl = "http://127.0.0.1:" + server.address().port;
const token = "fixture-token";
const env = {
  ...process.env,
  OPI_PI_PROXY_URL: proxyUrl, OPI_PI_PROXY_TOKEN: token,
  OPI_PI_MODEL_FILE: file("model.json"), OPI_PI_OPTIONS_FILE: file("options.json"),
};

function deadline(promise, label) {
  const controller = new AbortController();
  const guard = delay(5000, undefined, { signal: controller.signal }).then(() => assert.fail(label + " timed out"));
  return Promise.race([promise, guard]).finally(() => controller.abort());
}

function cancellation(scenario) {
  return scenario === "cancel" || scenario === "agent_cancel";
}

async function observePi(active) {
  const controller = new AbortController();
  const outcome = (async () => {
    const stream = streamProxy(model, context, {
      ...options, signal: controller.signal, proxyUrl, authToken: token, omittedByPi: true,
    });
    const events = [];
    for await (const observed of stream) {
      events.push(structuredClone(observed));
      if (active.scenario === "cancel" && observed.type === "start") controller.abort();
    }
    return { events, result: await stream.result() };
  })();
  return deadline(outcome, "Pi " + active.scenario).finally(() => controller.abort());
}

async function observeRust(binary, active) {
  const child = spawn(binary, [active.scenario], { env, stdio: ["pipe", "pipe", "pipe"], timeout: 10000 });
  let stdout = "", stderr = "";
  child.stdout.setEncoding("utf8").on("data", (data) => {
    stdout += data;
    if (active.scenario === "agent_text" && stdout.includes("雪")) active.firstText.resolve();
  });
  child.stderr.setEncoding("utf8").on("data", (data) => { stderr += data; });
  const exited = once(child, "close");
  try {
    if (cancellation(active.scenario)) {
      assert.equal(await deadline(Promise.race([
        active.closed.promise, exited.then(() => assert.fail("Rust exited before peer disconnect: " + stderr)),
      ]), "Rust peer disconnect"), true);
      child.stdin.end("peer-closed\n");
    } else {
      child.stdin.end();
    }
    const [code] = await deadline(exited, "Rust " + active.scenario);
    assert.equal(code, 0, stderr);
    return stdout;
  } finally {
    if (child.exitCode === null) child.kill();
  }
}

async function observePiAgent(scenario) {
  const continuing = scenario === "agent_continue";
  const agent = new Agent({
    initialState: {
      model,
      messages: continuing ? [{ role: "user", content: "high level", timestamp: 1 }] : [],
    },
    streamFn: (activeModel, input, request) => streamProxy(activeModel, input, {
      ...request, ...options, proxyUrl, authToken: token,
    }),
  });
  const events = [];
  agent.subscribe((event) => {
    assert.equal(agent.state.isStreaming, true);
    events.push(structuredClone(event));
    if (scenario === "agent_cancel" && event.type === "message_start" && event.message.role === "assistant") {
      agent.abort();
    }
  });
  try {
    await deadline(continuing ? agent.continue() : agent.prompt("high level"), "Pi " + scenario);
    await agent.waitForIdle();
    assert.equal(agent.state.isStreaming, false);
    return events;
  } finally {
    agent.abort();
  }
}

function agentSequence(events, rust) {
  const typeNames = {
    AgentStart: "agent_start", TurnStart: "turn_start", MessageStart: "message_start",
    MessageEnd: "message_end", MessageUpdate: "message_update", TurnEnd: "turn_end", AgentEnd: "agent_end",
  };
  return events.map(event => {
    const type = rust ? typeNames[event.type] : event.type;
    assert.ok(type, "unexpected Agent event: " + event.type);
    if (type === "message_start") return [type, event.message.role];
    if (type === "message_end" || type === "turn_end") {
      return [type, event.message.role, event.message.stopReason ?? event.message.stop_reason ?? null];
    }
    if (type === "message_update") {
      return [type, (event.assistantMessageEvent ?? event.assistant_event).type];
    }
    if (type === "agent_end") {
      return [type, (rust ? event.new_messages : event.messages).map(message => message.role)];
    }
    return [type];
  });
}

const stop = (reason) => reason === "tool_use" ? "toolUse" : reason;
const optional = (key, value) => value == null ? {} : { [key]: value };
function rustContent(block) {
  if (block.type === "text") return { type: "text", text: block.text, ...optional("textSignature", block.signature) };
  if (block.type === "thinking") {
    return { type: "thinking", thinking: block.thinking, ...optional("thinkingSignature", block.signature) };
  }
  assert.equal(block.type, "tool_call");
  const call = block.tool_call;
  return {
    type: "toolCall", id: call.id, name: call.name, arguments: JSON.parse(call.arguments),
    ...optional("namespace", call.namespace), ...optional("argumentsError", call.arguments_error),
    ...optional("thoughtSignature", call.signature),
  };
}
function normalizeRust(message) {
  const u = message.usage;
  const cost = u.cost;
  return {
    role: "assistant", api: message.wire, provider: message.provider, model: message.model,
    content: message.content.map(rustContent), stopReason: stop(message.stop_reason),
    ...optional("errorMessage", message.error_message),
    ...optional("providerThinkingLevel", message.provider_thinking_level),
    usage: {
      input: u.input_tokens, output: u.output_tokens, cacheRead: u.cache_read_tokens,
      cacheWrite: u.cache_write_tokens, totalTokens: u.total_tokens,
      ...optional("cacheWrite1h", u.cache_write_1h_tokens), ...optional("reasoning", u.reasoning_tokens),
      cost: {
        input: cost.input_cost, output: cost.output_cost, cacheRead: cost.cache_read_cost,
        cacheWrite: cost.cache_write_cost, total: cost.total,
        ...(cost.total_from_provider ? { totalFromProvider: true } : {}),
      },
    },
  };
}

function compare(scenario, pi, rust) {
  const types = (events) => events.map((event) => event.type);
  const target = {
    ok: ["start", "text_start", "text_delta", "text_end", "thinking_start", "thinking_delta", "thinking_end",
         "toolcall_start", "toolcall_delta", "toolcall_end", "done"],
    http_forbidden: ["error"],
    eof_missing_terminal: ["start", "text_start", "text_delta", "error"],
    cancel: ["start", "error"],
  };
  assert.deepEqual(types(pi.events), target[scenario]);
  assert.deepEqual(types(rust.events).map(type => type.replace(/^tool_call_/, "toolcall_")), target[scenario]);
  const { timestamp, durationMs, ...expected } = pi.result;
  const actual = normalizeRust(rust.result);
  if (scenario === "ok") {
    assert.deepEqual(rustContent(rust.events.find(e => e.type === "tool_call_delta").partial.content[2]).arguments,
                     { value: "pre" });
    assert.equal(actual.content[2].namespace, "dynamic_tools");
    assert.equal(actual.content[2].argumentsError, "invalid fixture args");
  }
  if (scenario === "http_forbidden") {
    assert.equal(expected.errorMessage, "Proxy error: " + forbidden);
    assert.equal(actual.errorMessage, "Proxy error: 403 Forbidden");
    assert.match(rust.events[0].cause, /^authentication failed:/);
    assert.doesNotMatch(JSON.stringify(rust), /private payload/);
    expected.errorMessage = actual.errorMessage;
  }
  assert.deepEqual(actual, expected);
}

const traces = [];
const agentTraces = [];
try {
  for (let repetition = 1; repetition <= 3; repetition++) {
    for (const scenario of ["ok", "http_forbidden", "eof_missing_terminal", "cancel"]) {
      current = { client: "pi", scenario, closed: Promise.withResolvers() };
      const pi = await observePi(current);
      const piClosed = scenario === "cancel" ? await deadline(current.closed.promise, "Pi peer disconnect") : null;
      current = { client: "rust", scenario, closed: Promise.withResolvers() };
      const rust = JSON.parse(await observeRust(wireBinary, current));
      const rustClosed = scenario === "cancel" ? await current.closed.promise : null;
      if (scenario === "cancel") assert.deepEqual([piClosed, rustClosed], [true, true]);
      compare(scenario, pi, rust);
      traces.push({ scenario, repetition, pi, rust, piClosed, rustClosed });
    }
    for (const scenario of ["agent_continue", "agent_forbidden", "agent_cancel"]) {
      current = { client: "pi-high-level", scenario, closed: Promise.withResolvers() };
      const pi = await observePiAgent(scenario);
      const piClosed = cancellation(scenario) ? await deadline(current.closed.promise, "Pi Agent disconnect") : null;
      current = { client: "rust-high-level", scenario, closed: Promise.withResolvers() };
      const rust = JSON.parse(await observeRust(wireBinary, current));
      const rustClosed = cancellation(scenario) ? await current.closed.promise : null;
      const sequence = agentSequence(pi, false);
      assert.deepEqual(agentSequence(rust.events, true), sequence);
      assert.equal(rust.status, { agent_continue: "ok", agent_forbidden: "forbidden", agent_cancel: "cancelled" }[scenario]);
      if (cancellation(scenario)) {
        assert.deepEqual([piClosed, rustClosed], [true, true]);
        assert.deepEqual(rust.durable.map(message => message.role), ["user"]);
      }
      agentTraces.push({ scenario, repetition, pi, rust, sequence, piClosed, rustClosed });
    }
  }
  current = { client: "rust-agent", scenario: "agent_text", firstText: Promise.withResolvers() };
  const agent = await observeRust(agentBinary, current);
  assert.equal(agent.replaceAll("\r\n", "\n"), "雪\nAgent finished\n");
  assert.equal(requests.length, 43);
  for (const request of requests) {
    assert.deepEqual([request.method, request.path, request.contentType, request.authenticated],
                     ["POST", "/api/stream", "application/json", true]);
    if (request.client === "rust-agent") {
      const [user] = request.body.context.messages;
      assert.ok(Number.isSafeInteger(user.timestamp));
      assert.deepEqual({ ...user, timestamp: 1 },
                       { role: "user", content: "Say hello through the proxy.", timestamp: 1 });
      assert.deepEqual(request.body.model, model);
      assert.deepEqual(request.body.options, {});
    } else if (request.client.endsWith("-high-level")) {
      const [user] = request.body.context.messages;
      assert.equal(request.body.context.messages.length, 1);
      const original = typeof user.content === "string" ? user.content : user.content[0].text;
      assert.equal(original, "high level");
      assert.equal(user.role, "user");
      assert.ok(Number.isSafeInteger(user.timestamp));
      if (request.scenario === "agent_continue") assert.equal(user.timestamp, 1);
      assert.deepEqual(request.body.model, model);
      assert.deepEqual(request.body.options, options);
    } else {
      assert.deepEqual(request.body, { model, context, options });
    }
  }
  assert.deepEqual(peerErrors, []);
  console.log(JSON.stringify({
    revision, packageHashes, node: process.version, platform: [process.platform, process.arch],
    scenariosPassed: traces.length + agentTraces.length + 1,
    requests, traces, agentTraces, agent: { stdout: agent, deltaBeforeTerminal: true },
  }, null, 2));
} finally {
  server.closeAllConnections();
  await new Promise(resolveClose => server.close(resolveClose));
}
