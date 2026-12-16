import assert from "node:assert/strict";
import { execFile, spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { once } from "node:events";
import { readFile } from "node:fs/promises";
import { createSecureServer } from "node:http2";
import { createServer } from "node:https";
import { dirname, join } from "node:path";
import { createInterface } from "node:readline";
import { setTimeout as sleep } from "node:timers/promises";
import { pathToFileURL } from "node:url";
import { promisify } from "node:util";

import { awsFrame } from "../wire_q05_frames.mjs";

const [snapshot, executable, manifest, tls, duplicatePeer] = process.argv.slice(2);
const fixture = JSON.parse(await readFile(manifest, "utf8"));
const cases = new Map(fixture.cases.map(step => [step.id, step]));
const root = pathToFileURL(join(dirname(snapshot), "package.json")).href;
const { createModels } = await import(import.meta.resolve("@earendil-works/pi-ai", root));
const { amazonBedrockProvider } = await import(import.meta.resolve("@earendil-works/pi-ai/providers/amazon-bedrock", root));
const { cleanupSessionResources } = await import(import.meta.resolve("@earendil-works/pi-ai/session-resources", root));
const env = {
  AWS_ACCESS_KEY_ID: "FIXTUREBEDROCK",
  AWS_SECRET_ACCESS_KEY: "fixture-only-secret",
  AWS_SESSION_TOKEN: "fixture-only-session",
  AWS_REGION: "us-east-1", AWS_EC2_METADATA_DISABLED: "true",
};
const models = createModels();
models.setProvider(amazonBedrockProvider());
const wire = { pi: {}, rust: {} };
const held = [];
const sockets = new Set();
const peerErrors = [];

async function respond(request, response) {
  if (request.method === "GET" && request.url.startsWith("/released/")) {
    const [, , side, id] = request.url.split("/");
    const check = held.find(item => item.side === side && item.id === id);
    assert.ok(check, "held response was opened");
    for (let i = 0; i < 80 && !check.closed; i++) await sleep(20);
    assert.ok(check.closed && !check.finished, "held response released while its client is live");
    check.acknowledged = true;
    response.writeHead(204, { connection: "close" }).end();
    return;
  }
  const [side, id] = request.headers["x-fixture-case"].split("/");
  const step = cases.get(id);
  assert.equal(request.httpVersion, step.http2 ? "2.0" : "1.1");
  if (step.http2) assert.equal(request.stream.session.alpnProtocol, "h2");
  assert.equal(request.method, "POST");
  assert.equal(request.url, "/model/" + encodeURIComponent(step.model) + "/converse-stream");
  const headers = request.headers;
  assert.match(headers.authorization, /^AWS4-HMAC-SHA256 Credential=FIXTUREBEDROCK\/\d{8}\/us-east-1\/bedrock\/aws4_request,/);
  assert.equal(headers["x-amz-security-token"], env.AWS_SESSION_TOKEN);
  assert.match(headers["x-amz-date"], /^\d{8}T\d{6}Z$/);
  const bytes = [];
  for await (const item of request) bytes.push(item);
  const payload = Buffer.concat(bytes);
  assert.equal(headers["x-amz-content-sha256"], createHash("sha256").update(payload).digest("hex"));
  const requests = wire[side][id] ??= [];
  const reply = step.replies[requests.length] ?? "unexpected";
  const faults = {
    throttle: [429, "ThrottlingException", "fixture rate limit"],
    transient: [503, "ServiceUnavailableException", "fixture unavailable"],
    strict: [400, "ValidationException", "The compiled grammar is too large"],
    validation: [400, "ValidationException", "fixture rejected at peer"],
    unexpected: [400, "ValidationException", "unexpected fixture send"],
  };
  const status = faults[reply]?.[0] ?? 200;
  const retryHeaders = status !== 200 && step.retryHeaders;
  requests.push({ status, reply, body: JSON.parse(payload), path: request.url,
    httpVersion: request.httpVersion,
    ...(retryHeaders && { retryHeaders }),
    invocation: headers["amz-sdk-invocation-id"] ?? null, attempt: headers["amz-sdk-request"] ?? null });
  if (status !== 200) {
    const [, name, message] = faults[reply];
    const fields = [
      "content-type", "application/json", "x-amzn-errortype", name,
      "x-amzn-requestid", id, ...(retryHeaders || []).flat(),
    ];
    if (step.http2) {
      response.stream.respond([":status", status, ...fields]);
      response.stream.end(JSON.stringify({ message }));
    } else {
      response.writeHead(status, [...fields, "connection", "close"]).end(JSON.stringify({ message }));
    }
    return;
  }
  response.writeHead(200, { "content-type": "application/vnd.amazon.eventstream",
    ...(!step.http2 && { connection: "close" }) });
  response.write(awsFrame("messageStart", { role: "assistant" }));
  response.write(awsFrame("contentBlockDelta", { contentBlockIndex: 0, delta: { text: "sample" } }));
  if (reply === "hold") {
    const check = { side, id, finished: false, closed: false, acknowledged: false };
    held.push(check);
    request.socket.once("close", () => { check.closed = true; });
    response.once("finish", () => { check.finished = true; });
    return;
  }
  response.write(awsFrame("contentBlockStop", { contentBlockIndex: 0 }));
  response.write(awsFrame("messageStop", { stopReason: step.reason ?? "end_turn" }));
  // Put the trace and usage in a subsequent write, including for a rejected message.
  await new Promise(resolve => setImmediate(resolve));
  response.end(awsFrame("metadata", fixture.tail));
}

const tlsOptions = {
  cert: await readFile(join(tls, "server.pem")), key: await readFile(join(tls, "server.key")),
};
const handle = (request, response) => {
  respond(request, response).catch(error => {
    peerErrors.push(String(error));
    response.destroy();
  });
};
const peer = createServer(tlsOptions, handle);
const h2Peer = createSecureServer(tlsOptions, handle);
for (const server of [peer, h2Peer]) {
  server.on("connection", socket => {
    sockets.add(socket);
    socket.once("close", () => sockets.delete(socket));
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
}
const origin = "https://127.0.0.1:" + peer.address().port;
const h2Origin = "https://127.0.0.1:" + h2Peer.address().port;

// Accelerate SDK backoff only. Network timers still use real time. For
// adaptive cases, keep the Smithy limiter's wall clock under fixture control.
async function withSmithyClock(step, trace, abort, run) {
  const adaptive = (step.cancel != null && step.cancel !== "backoff") || step.adaptive === true;
  const originalTimeout = globalThis.setTimeout;
  const originalDate = Date.now;
  const originalRandom = Math.random;
  const draws = fixture.draws.values();
  let wall = 100_000;
  let retryWaits = 0;
  Date.now = () => {
    if (!adaptive && !step.retryHeaders) return originalDate();
    const stack = new Error().stack;
    if (adaptive && stack.includes("DefaultRateLimiter")) return wall;
    if (step.retryHeaders &&
      (stack.includes("parseRetryAfterHeader") || stack.includes("StandardRetryStrategy.refreshRetryTokenForRetry"))) {
      return 1_800_000_000_000;
    }
    return originalDate();
  };
  Math.random = () => new Error().stack.includes("DefaultRetryBackoffStrategy")
    ? draws.next().value : originalRandom();
  globalThis.setTimeout = (callback, delay, ...args) => {
    const stack = new Error().stack;
    if (stack.includes("StandardRetryStrategy.refreshRetryTokenForRetry")) {
      trace.backoffs.push(delay);
      if (step.cancel === "backoff") queueMicrotask(abort);
      if (step.adaptive) wall += 2_500;
      else if (adaptive && step.cancel !== "retry" && step.cancel !== "recheck") wall = 102_500;
      return originalTimeout(callback, 1, ...args);
    }
    if (adaptive && stack.includes("DefaultRateLimiter.acquireTokenBucket")) {
      trace.gates++;
      if (step.cancel === "recheck" && ++retryWaits === 1) {
        wall = 100_250;
        return originalTimeout(callback, 1, ...args);
      }
      trace.order.push("gate");
      queueMicrotask(abort);
      // An abandoned Smithy timer refills once and then completes. It can
      // consume its token but must never cause a POST after abort.
      wall += Math.ceil(delay) + 1;
      return originalTimeout(callback, 1, ...args);
    }
    return originalTimeout(callback, delay, ...args);
  };
  try {
    await run(() => { wall = 105_000; });
    if (trace.gates) await sleep(15);
  } finally {
    globalThis.setTimeout = originalTimeout;
    Date.now = originalDate;
    Math.random = originalRandom;
  }
}

async function observe(step, duplicateOrigin) {
  const baseUrl = step.repeatedStandard ? duplicateOrigin : step.http2 ? h2Origin : origin;
  const model = { ...models.getModel("amazon-bedrock", step.model), baseUrl };
  assert.equal(model.id, step.model);
  process.env.AWS_MAX_ATTEMPTS = String(step.maxAttempts);
  process.env.AWS_RETRY_MODE = (step.cancel && step.cancel !== "backoff") || step.cleanup || step.adaptive
    ? "adaptive" : "standard";
  const trace = { order: [], raw: [], stream: [], metadata: [], gates: 0, backoffs: [] };
  const sessionId = "native-fixture/" + (step.cleanup ?? step.id);
  if (step.cleanup) {
    cleanupSessionResources(sessionId);
    trace.order.push("cleanup");
  }
  const controller = new AbortController();
  const abort = () => { trace.order.push("cancel"); controller.abort(); };
  const options = {
    env: step.http2 ? env : { ...env, AWS_BEDROCK_FORCE_HTTP1: "1" },
    maxTokens: fixture.maxTokens, cacheRetention: "none", signal: controller.signal,
    sessionId, headers: { "x-fixture-case": "pi/" + step.id },
    ...(Object.hasOwn(step, "metadata") && { requestMetadata: step.metadata }),
    ...(step.toolChoice && { toolChoice: { type: "tool", name: "lookup" }, temperature: 0.25 }),
    onResponse: ({ status }) => trace.order.push("http:" + status),
    onProviderStreamEvent(event) {
      const name = Object.keys(event)[0];
      trace.raw.push(name);
      if (name === "metadata") {
        trace.tail = event.metadata;
        if (step.failTail) throw new Error("fixture tail observer");
      }
    },
  };
  const tools = step.strict || step.toolChoice ? [{
    name: "lookup", description: "lookup", parameters: fixture.schema,
    ...(step.strict && { constrainedSampling: { type: "json_schema", strict: "prefer" } }),
  }] : [];
  await withSmithyClock(step, trace, abort, async grantRebuild => {
    options.onPayload = body => {
      trace.order.push("payload");
      trace.metadata.push(body.requestMetadata ?? null);
      if (step.cancel === "after" && trace.metadata.length === 2) grantRebuild();
      return step.patch ? { ...body, ...step.patch } : undefined;
    };
    const stream = models.stream(model, { tools, messages: [
      { role: "user", content: [{ type: "text", text: "fixture" }], timestamp: 0 },
    ] }, options);
    for await (const event of stream) {
      trace.stream.push(event.type);
      if (event.type === "text_delta" && step.cancel === "after") abort();
    }
    const result = await stream.result();
    trace.terminal = {
      stop: result.stopReason, rawStop: result.rawStopReason ?? null,
      usage: [result.usage.input, result.usage.output],
      text: result.content.filter(item => item.type === "text").map(item => item.text).join(""),
      error: result.errorMessage ?? null,
    };
  });
  if (step.cancel === "after") {
    const ack = await fetch(origin + "/released/pi/" + step.id);
    assert.equal(ack.status, 204);
  }
  return trace;
}

// Node's server rejects repeated Retry-After fields. Use a second TLS peer
// which can encode both field lines into the same HTTP/2 header block.
const success = Buffer.concat([
  awsFrame("messageStart", { role: "assistant" }),
  awsFrame("contentBlockDelta", { contentBlockIndex: 0, delta: { text: "sample" } }),
  awsFrame("contentBlockStop", { contentBlockIndex: 0 }),
  awsFrame("messageStop", { stopReason: "end_turn" }),
  awsFrame("metadata", fixture.tail),
]);
const duplicate = spawn(duplicatePeer, [manifest, tls, JSON.stringify([...success])],
  { stdio: ["pipe", "pipe", "inherit"] });
const peerExit = once(duplicate, "close");
const peerLines = createInterface({ input: duplicate.stdout })[Symbol.asyncIterator]();
try {
  const { origin: duplicateOrigin } = JSON.parse((await peerLines.next()).value);
  const pi = {};
  for (const step of fixture.cases) pi[step.id] = await observe(step, duplicateOrigin);
  const { stdout } = await promisify(execFile)(executable,
    [manifest, origin, h2Origin, duplicateOrigin, join(tls, "ca.pem"), JSON.stringify(env)],
    { timeout: 60_000, maxBuffer: 8 * 1024 * 1024 });
  duplicate.stdin.end();
  for await (const line of peerLines) {
    const { side, id, post } = JSON.parse(line);
    (wire[side][id] ??= []).push(post);
  }
  assert.deepEqual(await peerExit, [0, null]);
  for (let attempt = 0; attempt < 80 && sockets.size; attempt++) await sleep(20);
  assert.deepEqual(peerErrors, []);
  process.stdout.write(JSON.stringify({ pi, rust: JSON.parse(stdout), wire, held, openSockets: sockets.size }));
} finally {
  if (duplicate.exitCode === null) duplicate.kill();
  for (const socket of sockets) socket.destroy();
  await Promise.all([peer, h2Peer].map(server => new Promise(resolve => server.close(resolve))));
}
