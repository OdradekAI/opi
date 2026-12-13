import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { once } from "node:events";
import { readFile } from "node:fs/promises";
import { createServer } from "node:https";
import { dirname, join } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { pathToFileURL } from "node:url";
import { promisify } from "node:util";
import { responseFrames } from "./wire_q05_frames.mjs";

const [snapshot, driver, input, tls] = process.argv.slice(2);
const fixture = JSON.parse(await readFile(input, "utf8"));
const calls = new Map(Object.values(fixture.cases).flat().filter(step => step.route).map(step => [step.id, step]));
const auth = {
  accessKeyId: "STRICTFIXTUREACCESS", secretAccessKey: "strict-fixture-secret",
  sessionToken: "strict-fixture-token", region: "us-west-2", apiKey: "sk-ant-api03-strict-fixture",
  injectedAccess: "INJECTEDFIXTUREACCESS", injectedApiKey: "sk-ant-api03-injected-fixture",
};
const env = {
  AWS_ACCESS_KEY_ID: auth.accessKeyId, AWS_SECRET_ACCESS_KEY: auth.secretAccessKey,
  AWS_SESSION_TOKEN: auth.sessionToken, AWS_REGION: auth.region, AWS_BEDROCK_FORCE_HTTP1: "1",
  AWS_EC2_METADATA_DISABLED: "true", ANTHROPIC_API_KEY: auth.apiKey,
  INJECTED_AWS_ACCESS_KEY_ID: auth.injectedAccess, INJECTED_ANTHROPIC_API_KEY: auth.injectedApiKey,
};
const canary = "private-strict-fixture-message";
const grammar = "The compiled grammar is too large";
const count = "Too many strict tools (21)";
const union = "Schemas contains too many parameters with union types (17)";
const replies = {
  grammar: [400, grammar], count: [400, count], union: [400, union],
  wrong: [400, count], "different-case": [400, count.toLowerCase()],
  "validation-422": [422, grammar], "validation-403": [403, grammar],
  conflict: [409, "another request is active"], unexpected: [400, "unexpected resend"],
  throttle: [429, "test throttle"], transient: [503, "test transient fault"],
  ok: [200], hold: [200], "stream-error": [200],
};

const wire = { pi: {}, rust: {} };
const live = new Set();
const jobs = new Set();
const errors = [];
let accepted = 0;
let closed = 0;
const held = [];
const peer = createServer({
  cert: await readFile(join(tls, "server.pem")), key: await readFile(join(tls, "server.key")),
}, (request, response) => {
  const task = send(request, response).catch(error => {
    errors.push(String(error));
    response.destroy();
  });
  jobs.add(task);
  task.finally(() => jobs.delete(task));
});
peer.on("connection", socket => {
  live.add(socket);
  accepted++;
  socket.once("close", () => {
    live.delete(socket);
    closed++;
  });
});

async function send(request, response) {
  if (request.method === "GET" && request.url.startsWith("/released/")) {
    const [, , side, id] = request.url.split("/");
    const record = held.find(check => check.id === id && check.side === side);
    assert.ok(record, id + " never opened a held stream");
    for (let attempt = 0; attempt < 100 && !record.released; attempt++) await sleep(20);
    assert.ok(record.released && !record.finished, id + " still owns the held stream");
    record.acknowledged = true;
    response.writeHead(204, { connection: "close" }).end();
    return;
  }
  const [side, id] = request.headers["x-fixture-step"].split("/");
  const step = calls.get(id);
  assert.ok(step && wire[side], id);
  assert.equal(request.method, "POST");
  const bedrock = step.route === "bedrock";
  const model = step.model ?? fixture.models[step.route];
  const path = new URL(request.url, "https://127.0.0.1");
  assert.equal(path.pathname, bedrock ? "/model/" + model + "/converse-stream" : "/v1/messages");
  const injected = step.compat === "direct" || step.compat === "complete-direct";
  if (bedrock) {
    const key = injected ? auth.injectedAccess : auth.accessKeyId;
    assert.ok(request.headers.authorization?.startsWith("AWS4-HMAC-SHA256 Credential=" + key + "/"));
    assert.equal(request.headers["x-amz-security-token"], auth.sessionToken);
  } else {
    assert.equal(request.headers["x-api-key"], injected ? auth.injectedApiKey : auth.apiKey);
  }
  const chunks = [];
  for await (const chunk of request) chunks.push(chunk);
  const body = JSON.parse(Buffer.concat(chunks));
  const requests = wire[side][id] ??= [];
  const reply = step.replies[requests.length] ?? "unexpected";
  const [status, message] = replies[reply];
  if (step.extraPrefer || step.optionalFields) {
    const strict = projections(body).filter(tool => tool.strict === true);
    const unionFields = strict.flatMap(tool => Object.values((bedrock ? tool.inputSchema.json : tool.input_schema).properties))
      .filter(field => field.anyOf).length;
    assert.equal(strict.length > 20, reply === "count", id);
    if (step.optionalFields) assert.equal(unionFields > 16, reply === "union", id);
  }
  requests.push({
    path: request.url, body, status, reply, auth: bedrock ? "sigv4" : "api-key",
    invocation: request.headers["amz-sdk-invocation-id"] ?? null,
    attempt: request.headers["amz-sdk-request"] ?? null,
    ...(step.compat && { credential: injected ? "injected" : step.effect === "missing-provider" ? "explicit" : "resolver" }),
  });
  if (status !== 200) {
    const type = { wrong: "OtherException", conflict: "ConflictException", throttle: "ThrottlingException",
      transient: "ServiceUnavailableException" }[reply] ?? "ValidationException";
    const headers = { "content-type": "application/json", connection: "close",
      "x-amzn-requestid": id, "retry-after-ms": "10",
      "x-amz-retry-after": step.effect === "abort-backoff" && status === 429 ? "1500" : "25" };
    if (bedrock) headers["x-amzn-errortype"] = type;
    response.writeHead(status, headers);
    const detail = message + " " + canary;
    response.end(JSON.stringify(bedrock ? { message: detail }
      : { type: "error", error: { type: reply === "wrong" ? "permission_error" : "invalid_request_error", message: detail } }));
    return;
  }
  const workload = reply === "hold" ? "cancel" : reply === "stream-error" ? "error" : "text";
  const frames = responseFrames({ family: step.route, model }, ["ready"], workload, { responseId: id });
  response.writeHead(status, { "content-type": frames.contentType, connection: "close", ...frames.headers });
  if (reply === "hold") {
    const record = { side, id, finished: false, released: false };
    held.push(record);
    response.once("finish", () => { record.finished = true; });
    request.socket.once("close", () => { record.released = true; });
    response.write(frames.body);
  } else {
    response.end(frames.body);
  }
}

const root = pathToFileURL(join(dirname(snapshot), "package.json")).href;
const load = name => import(import.meta.resolve("@earendil-works/" + name, root));
const [{ createModels, normalizeContext }, { Agent }, { cleanupSessionResources }, { anthropicProvider }, { amazonBedrockProvider }] =
  await Promise.all([load("pi-ai"), load("pi-agent-core"), load("pi-ai/session-resources"),
    load("pi-ai/providers/anthropic"), load("pi-ai/providers/amazon-bedrock")]);
const compat = [...calls.values()].some(step => step.compat) ? await load("pi-ai/compat") : null;

function projections(body) {
  return (body.tools ?? body.toolConfig?.tools ?? []).map(item => item.toolSpec ?? item);
}

function terminal(message) {
  if (!message) return null;
  const { diagnostics, errorMessage, content } = message;
  const exposed = JSON.stringify({ diagnostics, errorMessage });
  return {
    stop: message.stopReason,
    text: (content ?? []).filter(part => part.type === "text").map(part => part.text).join(""),
    downgrade: (diagnostics ?? []).filter(item => item.details?.reason === "strict_tool_limits_exceeded")
      .map(item => item.type),
    canary: exposed.includes(canary),
    leakedCredential: [auth.secretAccessKey, auth.sessionToken, auth.apiKey, auth.injectedApiKey].some(value => exposed.includes(value)),
  };
}

async function observeCall(step, models, origin) {
  const { route, id, entry, effect, session } = step;
  const provider = route === "bedrock" ? "amazon-bedrock" : route;
  const modelId = step.model ?? fixture.models[route];
  const record = step.compat ? compat.getModel(provider, modelId) : models.getModel(provider, modelId);
  assert.ok(record, "pinned catalog model");
  const model = { ...record, baseUrl: origin };
  if (effect === "missing-api") model.api = "fixture Missing API";
  if (effect === "missing-provider") model.provider = "fixture-unregistered";
  // Smithy's process configuration is separate from Pi's scoped auth env.
  process.env.AWS_RETRY_MODE = step.smithy;
  const totalAttempts = String(Math.min(step.retries + 1, step.hostAttempts));
  process.env.AWS_MAX_ATTEMPTS = totalAttempts;
  const trace = { id, phases: [], payloads: [], agent: [], stream: [], history: [], executes: 0 };
  const abort = new AbortController();
  let agent;
  function cancel() {
    trace.phases.push("cancel");
    if (agent) agent.abort();
    else abort.abort();
  }
  const names = [ ...(step.requireOnly ? [] : ["prefer"]), "require", "ordinary",
    ...Array.from({ length: step.extraPrefer }, (_, i) => "prefer_" + i) ];
  const tools = names.map(name => ({
      name, label: name, description: name, parameters: { type: "object", properties: Object.fromEntries(
        (name === "prefer" && step.optionalFields
          ? Array.from({ length: step.optionalFields }, (_, i) => "query_" + i) : ["query"])
          .map(key => [key, { type: "string" }]),
      ) },
      ...(name !== "ordinary" && { constrainedSampling: { type: "json_schema", strict: name === "require" ? "require" : "prefer" } }),
      async execute() {
        trace.executes++;
        return { content: [{ type: "text", text: "unexpected execution" }], details: {} };
      },
    }));
  const onPayload = async body => {
    trace.phases.push("payload");
    trace.payloads.push(structuredClone(projections(body)));
    if (trace.payloads.length !== 2) return;
    if (effect === "abort-variant") cancel();
  };
  const onResponse = async ({ status }) => {
    trace.phases.push("response:" + status);
    if (status === 429 && effect === "abort-backoff") setTimeout(cancel, 120).unref();
    if (status !== 400) return;
    if (effect === "abort-rejection") {
      cancel();
      await sleep(80);
      trace.phases.push("observer-released");
    } else if (effect === "cleanup-rejection") {
      cleanupSessionResources(session);
      trace.phases.push("cleanup");
    } else if (effect === "reject-response") {
      throw new Error("fixture response hook");
    }
  };
  const options = {
    env: { ...env, AWS_RETRY_MODE: step.smithy, AWS_MAX_ATTEMPTS: totalAttempts },
    maxRetries: step.retries, timeoutMs: 8_000, maxTokens: fixture.maxTokens,
    cacheRetention: "none", headers: { "x-fixture-step": "pi/" + id },
  };
  if (step.options === "native") {
    options.temperature = 0.25;
    options.toolChoice = "auto";
    if (route === "bedrock") options.requestMetadata = { fixture: "native" };
  } else if (step.options === "neutral") {
    options.temperature = 0.25;
    options.maxTokens = 41;
  }
  if (step.omitMax) delete options.maxTokens;
  if (effect === "missing-provider") options.apiKey = auth.apiKey;
  const track = event => {
    trace.stream.push(event.type);
    trace.phases.push("stream:" + event.type);
    if (effect === "abort-body" && event.type === "text_delta") cancel();
  };
  if (entry === "agent") {
    agent = new Agent({ sessionId: session ?? undefined, onPayload, onResponse,
      initialState: { model, tools },
      streamFn(selected, context, call) {
        const dispatch = step.compat ? compat : models;
        const stream = dispatch.streamSimple(selected, context, { ...call, ...options });
        return {
          async *[Symbol.asyncIterator]() {
            for await (const event of stream) {
              track(event);
              yield event;
            }
          },
          result: () => stream.result(),
        };
      },
    });
    agent.subscribe(event => {
      trace.agent.push(event.message ? event.type + ":" + event.message.role : event.type);
      trace.phases.push("agent:" + trace.agent.at(-1));
      if (event.type === "message_end" && event.message.role === "assistant") {
        trace.assistantEnd = terminal(event.message).text;
      }
    });
    await agent.prompt(fixture.prompt);
    trace.history = agent.state.messages.map(message => message.role);
    trace.terminal = terminal(agent.state.messages.findLast(message => message.role === "assistant"));
    if (step.compat) trace.compatibility = { delivery: "agent" };
  } else {
    const context = {
      messages: [{ role: "user", content: [{ type: "text", text: fixture.prompt }], timestamp: 0 }], tools,
    };
    const call = { ...options, signal: abort.signal, sessionId: session ?? undefined, onPayload, onResponse };
    if (effect === "pre-cancel") cancel();
    if (step.compat) {
      await observeCompatibility(step, model, context, call, trace, track);
    } else {
      const stream = models.streamSimple(model, context, call);
      for await (const event of stream) track(event);
      trace.terminal = terminal(await stream.result());
    }
  }
  if (effect === "abort-body") {
    const acknowledgement = await fetch(origin + "/released/pi/" + id);
    assert.equal(acknowledgement.status, 204);
  }
  return trace;
}

async function observeCompatibility(step, model, context, options, trace, track) {
  const metadata = trace.compatibility = { delivery: "sync-throw" };
  try {
    const entry = step.compat;
    let execution;
    switch (entry) {
      case "simple": execution = compat.streamSimple(model, context, options); break;
      case "native": execution = compat.stream(model, context, options); break;
      case "complete-simple": execution = compat.completeSimple(model, context, options); break;
      case "complete-native": execution = compat.complete(model, context, options); break;
      case "direct":
      case "complete-direct": {
        const normalized = normalizeContext(context);
        if (step.route === "bedrock") {
          const env = { ...options.env, AWS_ACCESS_KEY_ID: auth.injectedAccess };
          execution = compat.bedrockConverseStreamApi().stream(model, normalized, { ...options, env });
        } else {
          execution = compat.streamAnthropic(model, normalized, { ...options, apiKey: auth.injectedApiKey });
        }
        if (entry === "complete-direct") execution = execution.result();
        break;
      }
      default: throw new Error("unknown compatibility entry " + entry);
    }
    let result;
    if (entry.startsWith("complete-")) {
      metadata.delivery = "promise-rejection";
      result = await execution;
      metadata.delivery = "result";
    } else {
      metadata.delivery = "stream";
      for await (const event of execution) track(event);
      result = await execution.result();
    }
    trace.terminal = { ...terminal(result), model: result.model, responseId: result.responseId ?? null };
  } catch (error) {
    assert.equal(step.effect, "missing-api");
    assert.match(error.message, /No API provider registered for api: fixture Missing API/);
    trace.terminal = { stop: "error", text: "", downgrade: [], canary: false, leakedCredential: false };
  }
}

async function observePi(origin) {
  const collections = Array.from({ length: 2 }, () => {
    const models = createModels();
    models.setProvider(anthropicProvider());
    models.setProvider(amazonBedrockProvider());
    return models;
  });
  const result = {};
  for (const [name, steps] of Object.entries(fixture.cases)) {
    cleanupSessionResources();
    const traces = result[name] = [];
    for (const step of steps) {
      if (step.route) {
        traces.push(await observeCall(step, collections[step.collection], origin));
      } else {
        cleanupSessionResources(step.session ?? undefined);
        traces.push({ id: step.id, cleanup: "ok" });
      }
    }
  }
  return result;
}

// Wait for client cancellation to close held streams before teardown. A half
// sent response never calls end() in the fixture, including while waiting here.
async function settle() {
  for (let attempt = 0; attempt < 100 && (jobs.size || live.size); attempt++) await sleep(20);
  return { accepted, closed, live: live.size, jobs: jobs.size, held: structuredClone(held) };
}

peer.listen(0, "127.0.0.1");
await once(peer, "listening");
const origin = "https://127.0.0.1:" + peer.address().port;
try {
  const pi = await observePi(origin);
  const piResources = await settle();
  const child = await promisify(execFile)(driver,
    [input, origin, join(tls, "ca.pem"), JSON.stringify(env)],
    { timeout: 80_000, maxBuffer: 16 * 1024 * 1024 });
  const rust = JSON.parse(child.stdout);
  const resources = { pi: piResources, final: await settle() };
  assert.deepEqual(errors, []);
  process.stdout.write(JSON.stringify({ pi, rust, wire, resources }));
} finally {
  peer.closeAllConnections();
  peer.close();
}
