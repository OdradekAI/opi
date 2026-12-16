import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { randomInt } from "node:crypto";
import { once } from "node:events";
import { readFile } from "node:fs/promises";
import { createServer } from "node:http";
import { createServer as createTlsServer } from "node:https";
import { resolve } from "node:path";
import { createInterface } from "node:readline";
import { setTimeout as delay } from "node:timers/promises";
import { pathToFileURL } from "node:url";
import { zstdDecompressSync } from "node:zlib";
import { connectProxy } from "../codex_connect_proxy.mjs";

const [snapshot, candidate, dispatcherPath, certPath, keyPath] = process.argv.slice(2);
assert.ok(snapshot && candidate && [4, 7].includes(process.argv.length));
const tls = dispatcherPath ? { cert: await readFile(certPath), key: await readFile(keyPath) } : null;
const targets = new Map();
const proxy = tls ? await connectProxy(targets) : null;
if (proxy) {
  const { applyHttpProxySettings, configureHttpDispatcher } = await import(pathToFileURL(dispatcherPath).href);
  applyHttpProxySettings(proxy.url);
  configureHttpDispatcher();
}
const load = (file) => import(pathToFileURL(resolve(snapshot, file)).href);
const [{ createModels, cleanupSessionResources, normalizeContext }, { openaiCodexProvider }, { WebSocketServer }] =
  await Promise.all([
    load("packages/ai/dist/index.js"), load("packages/ai/dist/providers/openai-codex.js"),
    load("node_modules/ws/wrapper.mjs"),
  ]);
const { completion } = JSON.parse(await readFile(new URL(
  "../../../../../crates/opi-ai/tests/data/codex-connection-limit.json", import.meta.url,
), "utf8"));
const { frames: { partial } } = JSON.parse(await readFile(new URL(
  "../../../../../crates/opi-ai/tests/data/codex-websocket-idle-timeout.json", import.meta.url,
), "utf8"));
const claims = Buffer.from(JSON.stringify({
  "https://api.openai.com/auth": { chatgpt_account_id: "acct-1" },
})).toString("base64url");
const bearer = `fixture.${claims}.fixture`;
const call = (step, input, action = "complete", options = {}) => ({
  op: "call", step, input, action, session: "target", transport: "auto",
  cancel_after_delta: action.startsWith("cancel-"), ...options,
});
const warm = (options) => call("warm", ["one"], "seed", options);
const follow = (options) => call("follow", ["one", "two"], "complete", options);
const cleanup = { op: "cleanup", step: "cleanup", session: "target" };
const scenarios = new Map([
  ...["auto", "websocket-cached", "websocket"].map((transport) => [
    `reuse-${transport}`, [warm({ transport }), follow({ transport })],
  ]),
  ["idle-reconnect", [warm(), { op: "disconnect", step: "disconnect" }, follow()]],
  ["missing-context", [warm(), call("retry", ["one", "two"], "missing")]],
  ["repeated-limit", [warm(), call("retry", ["one", "two"], "limit"), call("sticky", ["one", "two", "three"])]],
  ["upgrade-status", [call("fallback", ["one"], "upgrade-503"), follow()]],
  ["pre-progress-eof", [call("fallback", ["one"], "eof"), follow()]],
  ["post-progress-close", [call("partial", ["one"], "close"), follow()]],
  ["post-progress-eof", [call("partial", ["one"], "partial-eof"), follow()]],
  ["cancel-websocket", [warm({ session: "control" }), call("target-warm", ["one"], "seed"),
    call("cancel", ["one", "two"], "cancel-ws"), cleanup,
    call("control-after", ["one", "two"], "complete", { session: "control" }),
    call("target-after", ["one", "two"], "complete")]],
  ["cancel-fallback", [call("cancel", ["one"], "cancel-sse"), cleanup, follow()]],
  ["sse-only", [call("sse", ["one"], "complete", { transport: "sse" })]],
]);

function frames(step, action) {
  if (action === "seed") {
    return [{ type: "response.done", response: {
      id: `resp_${step}`, model: "gpt-5.4", status: "completed", output: [],
      usage: { input_tokens: 5, output_tokens: 3, total_tokens: 8 },
    } }];
  }
  if (["close", "partial-eof", "cancel-ws", "cancel-sse"].includes(action)) {
    return partial.map((event) => event.type === "response.created"
      ? { ...event, response: { ...event.response, id: `resp_${step}` } } : event);
  }
  return completion.map((event) => event.type === "response.completed"
    ? { ...event, response: { ...event.response, id: `resp_${step}` } } : event);
}

async function peer() {
  let current;
  const requests = [];
  const faults = [];
  const sockets = [];
  const closes = [];
  const websocket = new WebSocketServer({ noServer: true });
  const capture = (kind, request) => ({
    step: current.step, kind, method: request.method, path: request.url, headers: request.headers,
  });
  const onPost = async (request, response) => {
    assert.equal(request.method, "POST");
    const buffers = [];
    for await (const chunk of request) buffers.push(chunk);
    const raw = Buffer.concat(buffers);
    const zip = request.headers["content-encoding"];
    assert.ok(zip === undefined || zip === "zstd", `Unexpected encoding ${zip}`);
    const body = JSON.parse(zip === "zstd" ? zstdDecompressSync(raw) : raw);
    requests.push({ ...capture("post", request), body });
    const { step, action } = current;
    const sse = frames(step, action).map((event) => `data: ${JSON.stringify(event)}\n\n`).join("");
    response.writeHead(200, { "content-type": "text/event-stream", connection: "close" });
    if (action === "cancel-sse") {
      const early = Promise.withResolvers();
      current.release = early.promise;
      response.on("close", () => early.resolve({ early: !response.writableFinished }));
      response.write(sse);
    } else {
      response.end(sse);
    }
  };
  const handle = (request, response) => {
    onPost(request, response).catch((error) => {
      faults.push(String(error));
      response.destroy();
    });
  };
  const server = tls ? createTlsServer(tls, handle) : createServer(handle);
  server.on("upgrade", (request, socket, head) => {
    const connection = sockets.length + 1;
    const rejected = current.action === "upgrade-503";
    const record = { ...capture("upgrade", request), connection, status: rejected ? 503 : 101 };
    requests.push(record);
    const closed = Promise.withResolvers();
    const entry = { closed: closed.promise };
    sockets.push(entry);
    if (rejected) {
      socket.end("HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
      return;
    }
    websocket.handleUpgrade(request, socket, head, (ws) => {
      entry.ws = ws;
      ws.on("error", (error) => faults.push(String(error)));
      ws.on("close", (code, reason) => {
        const record = { connection, code, reason: reason.toString() };
        closes.push(record);
        closed.resolve(record);
      });
      ws.on("message", (bytes) => {
        try {
          const body = JSON.parse(bytes);
          const { step, action } = current;
          assert.equal(body.type, "response.create");
          requests.push({ step, kind: "create", connection, body });
          current.creates += 1;
          if (action === "eof" || action === "cancel-sse") {
            ws.terminate();
            return;
          }
          const code = action === "limit" ? "websocket_connection_limit_reached"
            : action === "missing" && current.creates === 1 ? "previous_response_not_found" : null;
          if (code) {
            if (action === "missing") ws.send(JSON.stringify({ type: "response.in_progress" }));
            ws.send(JSON.stringify({ type: "error", code, message: "fixture rejection" }));
            return;
          }
          for (const event of frames(step, action)) ws.send(JSON.stringify(event));
          if (action === "close") ws.close(1012, "fixture restart");
          if (action === "partial-eof") socket.end();
          if (["close", "partial-eof", "cancel-ws"].includes(action)) current.release = entry.closed;
        } catch (error) {
          faults.push(String(error));
          ws.terminate();
        }
      });
    });
  });
  // Some Windows ephemeral allocations hit the Fetch blocked-port list.
  // Bind in the dynamic/private range and retry reservations already in use.
  for (let attempt = 1; attempt <= 20; attempt++) {
    server.listen(randomInt(49152, 65536), "127.0.0.1");
    try {
      await once(server, "listening");
      break;
    } catch (error) {
      if (attempt === 20 || !["EADDRINUSE", "EACCES"].includes(error.code)) throw error;
    }
  }
  const bounded = (task) => Promise.race([task, delay(1_500, null, { ref: false })]);
  return {
    port: server.address().port, requests, closes, faults,
    begin(step) { current = { ...step, creates: 0 }; },
    released() { return current.release ? bounded(current.release) : null; },
    disconnect() {
      const entry = sockets.at(-1);
      entry.ws.close(1001, "fixture idle loss");
      return bounded(entry.closed);
    },
    confirmCloses() {
      return bounded(Promise.all(sockets.filter(({ ws }) => ws).map(({ closed }) => closed)));
    },
    async finish() {
      for (const ws of websocket.clients) ws.terminate();
      server.closeAllConnections();
      await new Promise((done) => server.close(done));
      websocket.close();
    },
  };
}

function upstream(port) {
  const baseUrl = `${tls ? "https" : "http"}://127.0.0.1:${port}/fixture`;
  const models = createModels();
  models.setProvider({
    ...openaiCodexProvider(), baseUrl,
    auth: { apiKey: { name: "Synthetic loopback bearer", async resolve() { return { auth: { apiKey: bearer, baseUrl } }; } } },
  });
  const model = {
    id: "gpt-5.4", name: "GPT-5.4", api: "openai-codex-responses", provider: "openai-codex",
    baseUrl, reasoning: true, input: ["text", "image"], contextWindow: 272000, maxTokens: 128000,
    cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
  };
  return {
    async command(step) {
      if (step.op === "cleanup") {
        assert.equal(cleanupSessionResources(step.session ?? undefined), undefined);
        return null;
      }
      const context = normalizeContext({
        systemPrompt: "system prompt",
        messages: step.input.map((content) => ({ role: "user", content, timestamp: 0 })),
        tools: [{ name: "read", description: "Read a file", parameters: { type: "object" } }],
      });
      const controller = new AbortController();
      const events = [];
      const callbacks = [];
      const payloads = [];
      const source = models.streamSimple(model, context, {
        transport: step.transport, sessionId: step.session, cacheRetention: "short",
        reasoning: "high", temperature: 0.2, maxRetries: 0,
        signal: AbortSignal.any([controller.signal, AbortSignal.timeout(5_000)]),
        onPayload(body) { callbacks.push("payload"); payloads.push(structuredClone(body)); },
        onResponse({ status }) { callbacks.push(`response:${status}`); },
        onProviderStreamEvent(event) { callbacks.push(`raw:${event.type ?? ""}`); },
      });
      for await (const event of source) {
        events.push(event.type);
        if (step.cancel_after_delta && event.type === "text_delta") controller.abort();
      }
      const message = await source.result();
      return {
        events, callbacks, payloads, stop: message.stopReason, responseId: message.responseId ?? null,
        text: message.content.filter(({ type }) => type === "text").map(({ text }) => text).join(""),
        usage: [message.usage.input, message.usage.output, message.usage.cacheRead, message.usage.totalTokens],
        cancelled: controller.signal.aborted && message.stopReason === "aborted",
        error: message.errorMessage ?? null, diagnostics: message.diagnostics ?? [],
      };
    },
    async finish() { cleanupSessionResources(); },
  };
}

function rust(port) {
  const child = spawn(candidate, ["--ignored", "--exact", "paired::observe_codex_transport", "--nocapture"], {
    env: { ...process.env, OPI_CODEX_REPLAY_PORT: String(port), OPI_CODEX_REPLAY_BEARER: bearer },
    stdio: ["pipe", "pipe", "pipe"], windowsHide: true,
  });
  const reader = createInterface({ input: child.stdout })[Symbol.asyncIterator]();
  let errors = "";
  child.stderr.setEncoding("utf8").on("data", (chunk) => { errors += chunk; });
  child.stdin.on("error", (error) => { errors += String(error); });
  const exited = once(child, "close");
  return {
    async command(step) {
      child.stdin.write(`${JSON.stringify(step)}\n`);
      let output = "";
      while (true) {
        const { value: line, done } = await reader.next();
        assert.ok(!done, `Rust fixture ended before ${step.step}: ${output}\n${errors}`);
        const index = line.indexOf("CODEX_REPLAY ");
        if (index >= 0) return JSON.parse(line.slice(index + "CODEX_REPLAY ".length));
        output += `${line}\n`;
      }
    },
    async finish() {
      child.stdin.end();
      const [code] = await exited;
      assert.equal(code, 0, errors);
    },
  };
}

async function observe(steps, driver) {
  const server = await peer();
  const domain = `127.0.0.1:${server.port}`;
  const firstTunnel = proxy?.records.length;
  if (proxy) targets.set(domain, { host: "127.0.0.1", port: server.port });
  const runtime = driver(server.port);
  const calls = {};
  try {
    for (const step of steps) {
      server.begin(step);
      const from = server.requests.length;
      const connectFrom = proxy?.records.length;
      const result = step.op === "disconnect" ? await server.disconnect() : await runtime.command(step);
      const released = await server.released();
      calls[step.step] = { result, requests: server.requests.slice(from), released,
        ...(proxy ? { connects: proxy.records.slice(connectFrom).map(({ status, authority }) => ({ status, authority })) } : {}) };
    }
    const end = { ...cleanup, step: "final-cleanup", session: null };
    server.begin(end);
    const from = server.requests.length;
    const finalCleanup = await runtime.command(end);
    const allSocketsReleased = await server.confirmCloses() !== null;
    if (proxy) await proxy.released();
    assert.deepEqual(server.faults, []);
    return { calls, closes: server.closes.slice(), finalCleanup, allSocketsReleased,
      cleanupRequests: server.requests.slice(from), ...(proxy ? { tunnels: proxy.records.slice(firstTunnel) } : {}) };
  } finally {
    try {
      await runtime.finish();
    } finally {
      await server.finish();
      targets.delete(domain);
    }
  }
}

try {
  const report = {};
  for (const [name, steps] of scenarios) {
    // Pi's module-level fallback is keyed by session ID and outlives cleanup.
    // Unique IDs isolate scenarios while both runtimes receive identical inputs.
    const scoped = steps.map((step) => step.session ? { ...step, session: `${name}-${step.session}` } : step);
    report[name] = { pi: await observe(scoped, upstream), rust: await observe(scoped, rust) };
  }
  console.log(JSON.stringify(report));
} finally {
  await proxy?.finish();
}
