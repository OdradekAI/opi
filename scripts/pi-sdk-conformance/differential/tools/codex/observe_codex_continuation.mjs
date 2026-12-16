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

const [snapshot, candidate, manifest, dispatcherPath, certPath, keyPath] = process.argv.slice(2);
const origin = "chatgpt.com";
const authority = `${origin}:443`;
const targets = new Map();
const proxyEvents = [];
let proxyStep;
const tls = dispatcherPath ? { cert: await readFile(certPath), key: await readFile(keyPath) } : null;
const proxy = tls && await connectProxy(targets, undefined, (entry) => {
  proxyEvents.push({ ...entry, step: proxyStep, at: performance.now() });
});
if (proxy) {
  const dispatcher = await import(pathToFileURL(dispatcherPath).href);
  dispatcher.applyHttpProxySettings(proxy.url);
  dispatcher.configureHttpDispatcher();
}
const urlFor = (port) => proxy ? `https://${origin}/backend-api` : `http://127.0.0.1:${port}/fixture`;
const load = (file) => import(pathToFileURL(resolve(snapshot, file)).href);
const [{ createModels, createProvider, normalizeContext, cleanupSessionResources }, { openaiCodexProvider }, { Sender, WebSocketServer }] =
  await Promise.all([
    load("packages/ai/dist/index.js"), load("packages/ai/dist/providers/openai-codex.js"),
    load("node_modules/ws/wrapper.mjs"),
  ]);
const cases = JSON.parse(await readFile(manifest, "utf8"));
const arrivalsByPort = new Map();
if (Object.values(cases).some((steps) => steps.some((step) => step.trace_mixed))) {
  // Observe native message delivery without awaiting Blob decoding or changing binaryType.
  globalThis.WebSocket = class extends globalThis.WebSocket {
    constructor(url, options) {
      super(url, options);
      const record = arrivalsByPort.get(Number(new URL(url).port));
      if (record) this.addEventListener("message", ({ data }) => {
        record(typeof data === "string" ? ["text", Buffer.byteLength(data)] : ["blob", data.size]);
      });
    }
  };
}
// Measure history replay with the provider modules already loaded. On WSL the
// first import from the Windows publication tree can consume the call deadline.
const chatApi = Object.values(cases).some((steps) => steps.some((step) => step.protocol === "chat"))
  ? await Promise.all([
    load("packages/ai/dist/api/openai-completions.lazy.js"),
    load("packages/ai/dist/api/openai-completions.js"),
  ]).then(([{ openAICompletionsApi }]) => openAICompletionsApi)
  : undefined;
const fixture = JSON.parse(await readFile(new URL(
  "../../../../../crates/opi-ai/tests/data/codex-terminal.json", import.meta.url,
), "utf8"));
function credential(variant = "primary") {
  const account = variant === "no-account" ? null : variant === "other" ? "acct-2" : "acct-1";
  const claims = Buffer.from(JSON.stringify(account ? {
    "https://api.openai.com/auth": { chatgpt_account_id: account },
  } : {})).toString("base64url");
  return { account, secret: `${variant === "revoked" ? "revoked" : "fixture"}.${claims}.fixture` };
}
const usage = { input_tokens: 9, output_tokens: 4, total_tokens: 13, input_tokens_details: { cached_tokens: 2 } };

function frameIdentity(event) {
  if (event.object === "chat.completion.chunk") {
    return ["chat.chunk", null, null, null, event.choices[0]?.delta.content ?? null, event.id];
  }
  return [event.type, event.output_index ?? null, event.item_id ?? event.item?.id ?? null,
    event.content_index ?? null, event.delta ?? null, event.response?.id ?? null];
}

function eventIdentity(event) {
  return [event.type, event.contentIndex ?? null, event.delta ?? event.content ?? null];
}

function interleaved(step, action) {
  const id = (index) => `msg_${step}_${index}`;
  const item = (index, content, status) => ({ type: "message", role: "assistant", id: id(index),
    phase: index === 0 ? "commentary" : "final_answer", content, status });
  const part = (index, contentIndex, data) => ({ type: "response.content_part.added", item_id: id(index),
    output_index: index, content_index: contentIndex, part: data });
  const delta = (index, value, refusal = false) => ({
    type: refusal ? "response.refusal.delta" : "response.output_text.delta", item_id: id(index),
    output_index: index, content_index: refusal ? 1 : 0, delta: value,
  });
  const added = (index) => ({ type: "response.output_item.added", output_index: index,
    item: item(index, [], "in_progress") });
  const done = (index, content) => ({ type: "response.output_item.done", output_index: index,
    item: item(index, content, "completed") });
  const text = (value = "") => ({ type: "output_text", text: value, annotations: [] });
  const refusal = (value = "") => ({ type: "refusal", refusal: value });
  const tool = fixture.content.tool.map((event) => ({ ...event, output_index: 2 }));
  const partial = [added(0), part(0, 0, text()), delta(0, "A-1"),
    added(1), part(1, 0, text()), delta(1, "B-1"),
    ...(action === "interleaved-tool" ? tool.slice(0, 2) : []),
    delta(0, "A-2🙂"), part(1, 1, refusal()), delta(1, "(refusal)", true), delta(1, "B-2")];
  return action === "interleaved-hold" ? partial : [
    ...partial, done(1, [text("B-1B-2"), refusal("(refusal)")]),
    ...(action === "interleaved-tool" ? tool.slice(2) : []), done(0, [text("A-1A-2🙂")]),
  ];
}

function frames(plan, action, model) {
  const step = plan.step;
  const id = `resp_${step}${action.endsWith("missing") || action.endsWith("limit") ? "_rejected" : ""}`;
  if (plan.protocol === "chat" && action === "complete") {
    const chunk = { id, object: "chat.completion.chunk", created: 0, model };
    return [
      { ...chunk, choices: [{ index: 0, delta: { role: "assistant", content: `answer-${step}` }, finish_reason: null }] },
      { ...chunk, choices: [{ index: 0, delta: {}, finish_reason: "stop" }],
        usage: { prompt_tokens: 9, completion_tokens: 4, total_tokens: 13, prompt_tokens_details: { cached_tokens: 2 } } },
    ];
  }
  const created = { type: "response.created", response: { id, model, status: "in_progress" } };
  const complete = { type: "response.completed", response: { id, model,
    status: "completed", output: [], usage } };
  const value = action === "text-missing" ? "partial before rejection" : `answer-${step}`;
  const text = fixture.content.text.map((event) => {
    const item = event.item ? { ...event.item, id: plan.text_id ?? `msg_${step}` } : null;
    if (item?.content?.length) {
      item.content = [{ type: "output_text", text: value }];
      item.phase = "text_phase" in plan ? plan.text_phase ?? undefined
        : action === "seed" ? "commentary" : "final_answer";
    }
    return { ...event, ...(item && { item }), ...(event.delta !== undefined && { delta: value }) };
  });
  if (action === "seed") {
    return [created, ...text, ...fixture.content.tool.map((event) => ({ ...event, output_index: 1 })), complete];
  }
  if (action === "complete") return [created, ...text, complete];
  if (action === "done-text") return [created, text.at(-1), complete];
  if (action.startsWith("interleaved")) {
    const content = interleaved(step, action);
    return [created, ...content, ...(action === "interleaved-hold" ? [] : [complete])];
  }
  if (action === "old-terminal") {
    return [created, { ...complete, response: { ...complete.response, id: "resp_warm" } },
      ...interleaved(step, "interleaved"), complete];
  }
  if (action.startsWith("reject-signature")) {
    const rejected = { type: "error", code: "invalid_value", message: "fixture rejected historical text item ID" };
    return action === "reject-signature-after-text" ? [created, ...text, rejected] : [rejected];
  }
  const code = action.endsWith("missing") ? "previous_response_not_found"
    : action.endsWith("limit") ? "websocket_connection_limit_reached" : "unexpected_request";
  const error = { type: "error", code, message: `fixture ${code}` };
  if (action === "text-missing") return [created, ...text, error];
  if (action.startsWith("metadata-")) return [created, error];
  return [error];
}

function wireFrame(data, opcode, fin = true) {
  return Sender.frame(data, { opcode, fin, mask: false, rsv1: false, readOnly: true });
}

function mixedPackets(step, action, model) {
  const plain = frames(step, "complete", model);
  const [created, added, part, delta, ended, terminal] = plain;
  const json = (event) => Buffer.from(JSON.stringify(event));
  const message = (event, binary = false) => wireFrame(json(event), binary ? 2 : 1);
  const gate = (event, binary = false) => ({ buffers: message(event, binary), decoded: event });
  const packet = (...buffers) => ({ buffers: buffers.flat() });
  const change = (value) => ({ ...delta, delta: value });
  const bom = Buffer.from("\ufeff");
  const invalid = wireFrame(Buffer.from("{"), 2);
  const fragment = (event, opcode, ping, finished = true) => {
    const bytes = json(event);
    const offset = event.delta === "A-2🙂" ? bytes.indexOf(Buffer.from("🙂")) + 2 : Math.floor(bytes.length / 2);
    return { ...packet(wireFrame(bytes.subarray(0, offset), opcode, false), wireFrame(Buffer.from(ping), 9),
      ...(finished ? [wireFrame(bytes.subarray(offset), 0)] : [])), decoded: finished ? event : undefined };
  };
  if (action === "complete") return [packet(...plain.map((event) => message(event)))];
  if (["mixed-ordered", "mixed-hold-fragment", "mixed-hold-text"].includes(action)) {
    const ordered = frames(step, action === "mixed-ordered" ? "interleaved-tool" : "interleaved-hold", model);
    const packets = (action === "mixed-hold-fragment" ? ordered.slice(0, 7) : ordered)
      .map((event, index) => {
        if (action === "mixed-ordered" && event.delta === "A-1") return fragment(event, 1, "split-text");
        if (action === "mixed-ordered" && event.delta === "A-2🙂") return fragment(event, 2, "split-binary");
        if (action !== "mixed-hold-fragment" && event === ordered.at(-1)) return packet(message(event, true));
        return gate(event, index % 2 === 0);
      });
    if (action === "mixed-hold-fragment") packets.push(fragment(ordered[7], 2, "cancel-fragment", false));
    return packets;
  }
  const prefix = [gate(created), gate(added), gate(part)];
  switch (action) {
    case "mixed-burst-deltas":
      return [...prefix, packet(message(change("first-"), true), message(change("second")), message(terminal, true))];
    case "mixed-burst-tool":
    case "mixed-burst-tool-end": {
      const tool = fixture.content.tool.map((event) => ({ ...event, output_index: 1 }));
      const gated = action === "mixed-burst-tool-end" ? 2 : 0;
      return [...[...plain.slice(0, -1), ...tool.slice(0, gated)].map((event) => gate(event)),
        packet(...tool.slice(gated).map((event) => message(event, true)), message(terminal))];
    }
    case "mixed-burst-terminal":
      return [...prefix, gate(delta), packet(message(terminal, true), message(change(" late")))];
    case "mixed-bom":
    case "mixed-text-bom":
      return [{ ...packet(wireFrame(Buffer.concat([bom, json(created)]), action === "mixed-bom" ? 2 : 1)), decoded: created },
        packet(...plain.slice(1).map((event) => message(event)))];
    case "mixed-empty":
      return [{ ...packet(wireFrame(Buffer.alloc(0), 1), wireFrame(Buffer.alloc(0), 2), wireFrame(bom, 2),
        wireFrame(bom, 1), message(created)), decoded: created },
      packet(...plain.slice(1).map((event) => message(event)))];
    case "mixed-replacement": {
      const illFormed = (event) => {
        const bytes = json(event);
        const index = bytes.indexOf("MARKER");
        assert.notEqual(index, -1);
        return wireFrame(Buffer.concat([bytes.subarray(0, index), Buffer.from([0xff, 0xe2, 0x82]),
          bytes.subarray(index + "MARKER".length)]), 2);
      };
      const marker = "aMARKERb";
      const replace = { ...ended, item: { ...ended.item, content: [{ type: "output_text", text: marker }] } };
      return [...prefix, packet(illFormed(change(marker)), illFormed(replace), message(terminal, true))];
    }
    case "mixed-bad-first":
      return [packet(invalid)];
    case "mixed-bad-after":
      return [...prefix, gate(delta), packet(invalid)];
    case "mixed-burst-bad":
      return [...prefix, packet(invalid, message(delta), message(terminal))];
    case "mixed-double-bom":
    case "mixed-double-text-bom":
      return [packet(wireFrame(Buffer.concat([bom, bom, json(created)]), action === "mixed-double-bom" ? 2 : 1))];
    case "mixed-whitespace":
      return [packet(wireFrame(Buffer.from(" \t\n"), 2))];
    default:
      throw new Error(`Unexpected mixed WebSocket action ${action}`);
  }
}

async function sendMixed(socket, close, step, record, model) {
  record.wire = [];
  record.pongs = [];
  for (const { buffers, decoded } of mixedPackets(step, record.action, model)) {
    if (socket.destroyed) break;
    const ack = decoded && Promise.withResolvers();
    if (ack) {
      const expected = JSON.stringify(frameIdentity(decoded));
      step.onDecoded = (frame) => { if (JSON.stringify(frame) === expected) ack.resolve(true); };
    }
    // Write the exact audited RFC 6455 bytes. Each burst uses one socket write;
    // decode-gated writes wait for the public provider event before continuing.
    const bytes = Buffer.concat(buffers);
    record.wire.push(bytes.toString("base64"));
    socket.write(bytes);
    if (ack && !await Promise.race([ack.promise, close.then(() => false)])) break;
  }
  step.onDecoded = undefined;
}

function rejectsHistory(step, body) {
  return step.reject_id !== undefined && body.input?.some((item) => item.id === step.reject_id);
}

async function peer() {
  const websocket = new WebSocketServer({ noServer: true });
  const sockets = [];
  const upgrades = new Set();
  const requests = [];
  const closes = [];
  const held = [];
  const faults = [];
  let current;
  const capture = (step, kind, request) => ({ step: step.step, kind, method: request.method,
    path: request.url, headers: request.headers, ...(step.trace_frames && { httpVersion: request.httpVersion }),
    ...(proxy && { at: performance.now(), originPort: request.socket.remotePort, sni: request.socket.servername,
      tls: request.socket.getProtocol(), httpVersion: request.httpVersion }),
    ms: performance.now() - step.begin });
  const authStatus = (step, request) => {
    if (step.protocol === "chat") {
      return request.headers.authorization === "Bearer fixture-chat" ? null : 401;
    }
    const expected = credential(step.expected_auth);
    if (request.headers.authorization !== `Bearer ${expected.secret}`) return 401;
    if (request.headers["chatgpt-account-id"] !== expected.account) return 403;
    return null;
  };
  const holdUntilClose = (step, emitter, action, early) => {
    const release = Promise.withResolvers();
    step.hold = release.promise;
    emitter.once("close", () => {
      const record = { step: step.step, action, early: early(), ms: performance.now() - step.begin };
      held.push(record);
      release.resolve(record);
    });
  };
  const onPost = async (request, response) => {
    const step = current;
    const wire = capture(step, "post", request);
    assert.equal(request.method, "POST");
    const chunks = [];
    for await (const chunk of request) chunks.push(chunk);
    const raw = Buffer.concat(chunks);
    const encoding = request.headers["content-encoding"];
    assert.ok(encoding === undefined || encoding === "zstd", `Unexpected encoding ${encoding}`);
    const body = JSON.parse(encoding === "zstd" ? zstdDecompressSync(raw) : raw);
    const configured = step.sse?.[step.posts++] ?? { status: 400, action: "unexpected" };
    const plan = rejectsHistory(step, body) ? { status: 400, action: "reject-signature" } : configured;
    if (step.check_auth) assert.equal(plan.status, authStatus(step, request) ?? plan.status);
    const record = { ...wire, body, status: plan.status ?? null, action: plan.action ?? null,
      ...(proxy && { bodyReadAt: performance.now() }) };
    requests.push(record);
    if (plan.action === "eof") {
      response.destroy();
      return;
    }
    if (plan.action?.startsWith("hold-")) {
      holdUntilClose(step, response, plan.action, () => !response.writableFinished);
      if (plan.action === "hold-headers") step.abort();
      else {
        response.writeHead(200, { "content-type": "text/event-stream" });
        response.flushHeaders();
      }
      return;
    }
    const headers = { connection: "close", ...plan.headers };
    if (plan.status !== 200) {
      response.writeHead(plan.status, { ...headers, "content-type": "application/json" });
      const error = plan.action === "reject-signature"
        ? { code: "invalid_value", message: "fixture rejected historical text item ID" }
        : plan.action === "quota"
          ? { code: "usage_limit_reached", message: "Monthly usage limit reached fixture-private-body" }
          : { code: "fixture_http_error", message: `fixture status ${plan.status}` };
      response.end(JSON.stringify({ error }));
      return;
    }
    response.writeHead(200, { ...headers, "content-type": "text/event-stream" });
    const sequence = frames(step, plan.action, body.model);
    if (step.trace_frames) record.sent = sequence.map(frameIdentity);
    response.end(sequence.map((frame) => `data: ${JSON.stringify(frame)}\n\n`).join("")
      + (step.protocol === "chat" ? "data: [DONE]\n\n" : ""));
  };
  const onRequest = (request, response) => {
    onPost(request, response).catch((error) => {
      faults.push(String(error));
      response.destroy();
    });
  };
  const server = tls ? createTlsServer(tls, onRequest) : createServer(onRequest);
  server.on("upgrade", (request, socket, head) => {
    upgrades.add(socket);
    socket.once("close", () => upgrades.delete(socket));
    const step = current;
    const status = step.upgrade === "hold" ? null
      : (step.check_auth && authStatus(step, request)) || step.upgrade || 101;
    if (status !== 101) {
      requests.push({ ...capture(step, "upgrade", request), status });
      if (status === null) {
        holdUntilClose(step, socket, "hold-upgrade", () => true);
        socket.once("end", () => socket.end());
        socket.resume();
        if (step.cancel === "upgrade") step.abort();
      } else socket.end(`HTTP/1.1 ${status} Fixture\r\nContent-Length: 0\r\nConnection: close\r\n\r\n`);
      return;
    }
    const connection = sockets.length + 1;
    requests.push({ ...capture(step, "upgrade", request), connection, status: 101 });
    websocket.handleUpgrade(request, socket, head, (ws) => {
      const close = Promise.withResolvers();
      sockets.push(close.promise);
      ws.on("error", (error) => faults.push(String(error)));
      ws.on("close", (code, reason) => {
        const record = { connection, code, reason: reason.toString(), step: current.step };
        closes.push(record);
        close.resolve(record);
      });
      let mixed;
      ws.on("pong", (payload) => {
        if (!mixed) return;
        const data = payload.toString();
        mixed.record.pongs.push(data);
        if (data === "cancel-fragment") mixed.step.abort();
      });
      ws.on("message", (bytes, binary) => {
        try {
          const body = JSON.parse(bytes);
          assert.equal(body.type, "response.create");
          const step = current;
          const configured = step.ws?.[step.creates++] ?? "unexpected";
          const action = rejectsHistory(step, body)
            ? step.reject_after_text ? "reject-signature-after-text" : "reject-signature" : configured;
          const record = { step: step.step, kind: "create", connection, body, action,
            ...(proxy && { at: performance.now(), originPort: socket.remotePort }),
            ms: performance.now() - step.begin };
          requests.push(record);
          if (step.trace_mixed) {
            record.clientOpcode = binary ? 2 : 1;
            mixed = { step, record };
            if (action.startsWith("mixed-hold-")) holdUntilClose(step, ws, action, () => true);
            sendMixed(socket, close.promise, step, record, body.model).catch((error) => {
              faults.push(String(error));
              ws.terminate();
            });
          } else if (action === "eof") ws.terminate();
          else {
            const sequence = frames(step, action, body.model);
            if (step.trace_frames) record.sent = sequence.map(frameIdentity);
            if (action === "interleaved-hold") holdUntilClose(step, ws, action, () => true);
            if (action === "interleaved-fragmented") {
              ws.once("pong", (value) => { record.pong = value.toString(); });
            }
            for (const frame of sequence) {
              const data = Buffer.from(JSON.stringify(frame));
              if (action === "interleaved-fragmented" && frame.delta === "A-2🙂") {
                const split = data.indexOf(Buffer.from("🙂")) + 2;
                ws.send(data.subarray(0, split), { binary: false, fin: false });
                ws.ping("split-text");
                ws.send(data.subarray(split), { binary: false, fin: true });
              } else ws.send(data, { binary: false });
            }
          }
        } catch (error) {
          faults.push(String(error));
          ws.terminate();
        }
      });
    });
  });
  // Use the dynamic port range to avoid Fetch's reserved ports on Windows.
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
    port: server.address().port, requests, closes, held, faults,
    begin(step, abort) { current = { ...step, abort, posts: 0, creates: 0, begin: performance.now() }; },
    decoded(frame) { current.onDecoded?.(frame); },
    released() { return current.hold ? bounded(current.hold) : null; },
    confirmCloses() { return bounded(Promise.all(sockets)); },
    async finish() {
      for (const ws of websocket.clients) ws.terminate();
      for (const socket of upgrades) socket.destroy();
      server.closeAllConnections();
      await new Promise((done) => server.close(done));
      websocket.close();
    },
  };
}

function upstream(port, _steps, noteDecoded) {
  const baseUrl = urlFor(port);
  const models = createModels();
  let auth = credential();
  models.setProvider({
    ...openaiCodexProvider(), baseUrl,
    auth: { apiKey: { name: "Synthetic loopback bearer", async resolve() {
      return { auth: { apiKey: auth.secret, baseUrl } };
    } } },
  });
  const model = {
    id: "gpt-5.4", name: "GPT-5.4", api: "openai-codex-responses", provider: "openai-codex",
    baseUrl, reasoning: true, input: ["text", "image"], contextWindow: 272000, maxTokens: 128000,
    cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
  };
  const history = new Map();
  let controller;
  return {
    cancel() { controller.abort(); },
    async command(step) {
      if (step.op === "cleanup") {
        assert.equal(cleanupSessionResources(step.session ?? undefined), undefined);
        return null;
      }
      const selected = step.protocol === "chat" ? {
        ...model, id: "gpt-4o", name: "GPT-4o", api: "openai-completions", provider: "openai",
        baseUrl: `http://127.0.0.1:${port}/v1`, reasoning: false, contextWindow: 128000, maxTokens: 16384,
      } : { ...model, id: step.model ?? model.id };
      if (step.protocol === "chat") {
        models.setProvider(createProvider({
          id: selected.provider, models: [selected], api: chatApi(),
          auth: { apiKey: { name: "Synthetic Chat key", async resolve() {
            return { auth: { apiKey: "fixture-chat", baseUrl: selected.baseUrl } };
          } } },
        }));
      }
      const messages = step.history.map((part) => {
        if (typeof part === "string") return { role: "user", content: part, timestamp: 0 };
        if (part.user) return { role: "user", content: part.user, timestamp: 0 };
        if (part.saved) return {
          role: "assistant", api: "wire" in part ? part.wire ?? undefined : "openai-codex-responses",
          provider: "openai-codex", model: "gpt-5.4",
          stopReason: "stop", usage: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, totalTokens: 0,
            cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 } },
          timestamp: 0, content: part.saved.map((block) => "thinking" in block
            ? { type: "thinking", thinking: block.thinking }
            : { type: "text", text: block.text, textSignature: block.signature ?? undefined }),
        };
        if (part.assistant) {
          const previous = history.get(part.assistant);
          if (!part.signatures) return previous;
          let textIndex = 0;
          const content = previous.content.map((block) => block.type === "text"
            ? { ...block, textSignature: part.signatures[textIndex++] ?? undefined } : block);
          assert.equal(textIndex, part.signatures.length);
          return { ...previous, content };
        }
        const tool = history.get(part.tool).content.find(({ type }) => type === "toolCall");
        return { role: "toolResult", toolCallId: tool.id, toolName: tool.name,
          content: [{ type: "text", text: "fixture tool result" }], isError: false, timestamp: 0 };
      });
      const context = normalizeContext({ systemPrompt: step.system ?? "system prompt", messages,
        tools: [{ name: "read", description: "Read a file", parameters: { type: "object" } }] });
      auth = credential(step.auth);
      controller = new AbortController();
      const order = [];
      const payloads = [];
      const rawFrames = [];
      const events = [];
      let backoffCancel;
      const options = {
        transport: step.transport ?? undefined, sessionId: step.session ?? undefined, cacheRetention: "short",
        reasoning: selected.reasoning ? "high" : undefined, temperature: 0.2,
        maxTokens: step.protocol === "chat" ? 4096 : undefined,
        maxRetries: step.retries, maxRetryDelayMs: step.retry_cap,
        headers: step.headers,
        transformHeaders: step.transform_headers && ((headers) => {
          order.push("transform-headers");
          return { ...headers, ...step.transform_headers };
        }),
        signal: AbortSignal.any([controller.signal, AbortSignal.timeout(8_000)]),
        onPayload(body) { order.push("payload"); payloads.push(structuredClone(body)); },
        onResponse({ status }) {
          order.push(`response:${status}`);
          if (step.cancel === "backoff" && status === 429) {
            backoffCancel = setTimeout(() => { order.push("cancel:backoff"); controller.abort(); }, 100);
          }
        },
        onProviderStreamEvent(event) {
          order.push(`raw:${event.type ?? "chat.chunk"}`);
          if (step.trace_frames) {
            const frame = frameIdentity(event);
            rawFrames.push(frame);
            if (step.trace_mixed) noteDecoded(frame);
          }
          if (step.cancel === "missing" && event.code === "previous_response_not_found") {
            order.push("cancel:missing");
            controller.abort();
          }
        },
      };
      const source = step.connect_ms === undefined ? models.streamSimple(selected, context, options)
        : models.stream(selected, context, { ...options, reasoningEffort: "high", websocketConnectTimeoutMs: step.connect_ms });
      try {
        for await (const event of source) {
          order.push(`event:${event.type}`);
          if (step.trace_frames) events.push(eventIdentity(event));
          if (step.cancel === "start" && event.type === "start") {
            order.push("cancel:start");
            controller.abort();
          }
          if (step.cancel === "text" && event.type === "text_delta" && event.delta === "B-2") {
            order.push("cancel:text");
            controller.abort();
          }
        }
        const message = await source.result();
        history.set(step.step, message);
        return { order, payloads, stop: message.stopReason, responseId: message.responseId ?? null,
          text: message.content.filter(({ type }) => type === "text").map(({ text }) => text),
          tools: message.content.filter(({ type }) => type === "toolCall")
            .map(({ id, name, arguments: args }) => ({ id, name, args })),
          usage: [message.usage.input, message.usage.output, message.usage.cacheRead, message.usage.totalTokens],
          error: message.errorMessage ?? null, detail: message.errorMessage ?? null,
          diagnostics: message.diagnostics ?? [], ...(step.trace_frames && { events, rawFrames,
            signatures: message.content.filter(({ type }) => type === "text")
              .map(({ textSignature }) => textSignature ?? null) }),
          ...(step.trace_history && { identity: [message.provider, message.api, message.model] }),
          ...(step.trace_mixed && { content: message.content.map((block) => block.type === "text"
            ? ["text", block.text, block.textSignature ?? null]
            : [block.type, block.id, block.name, block.arguments]) }) };
      } finally {
        clearTimeout(backoffCancel);
      }
    },
    finish() { cleanupSessionResources(); },
  };
}

function rust(port, steps, noteDecoded) {
  const args = [String(port)];
  if (steps.some((step) => step.connect_ms !== undefined)) args.push("native");
  const child = spawn(candidate, args, { stdio: ["pipe", "pipe", "pipe"], windowsHide: true,
    ...(proxy && { env: { ...process.env, OPI_CODEX_CONTINUATION_ORIGIN: urlFor(port) } }) });
  const reader = createInterface({ input: child.stdout })[Symbol.asyncIterator]();
  const exited = once(child, "close");
  let errors = "";
  child.stderr.setEncoding("utf8").on("data", (chunk) => { errors += chunk; });
  child.stdin.on("error", (error) => { errors += String(error); });
  async function result(step) {
    for (;;) {
      const line = await reader.next();
      if (line.done) throw new Error(`Rust ended during ${step}: ${errors}`);
      const entry = JSON.parse(line.value);
      if (!entry.decoded) return entry;
      noteDecoded(entry.decoded);
    }
  }
  return {
    cancel() { child.stdin.write("abort\n"); },
    async command(step) {
      child.stdin.write(`${JSON.stringify({ ...step, credential: credential(step.auth), trace_proxy: !!proxy })}\n`);
      const item = await Promise.race([result(step.step), delay(10_000, null, { ref: false })]);
      assert.ok(item, `Rust did not answer ${step.step}: ${errors}`);
      return item;
    },
    async finish() {
      child.stdin.end();
      const [code] = await exited;
      assert.equal(code, 0, errors);
    },
  };
}

// Take this sample while both clients and the tunnel peer still exist. A hold
// can only pass by closing both TCP legs, before cleanup or a following call.
async function tunnelCutoff(from) {
  function pending() {
    const states = new Map();
    for (const { tunnel, event } of proxyEvents.slice(from)) {
      if (event === "connect") states.set(tunnel, new Set(["client-close"]));
      if (event === "established") states.get(tunnel).add("origin-close");
      if (event.endsWith("-close")) states.get(tunnel).delete(event);
    }
    return [...states].filter(([, waiting]) => waiting.size).map(([tunnel]) => tunnel);
  }
  const deadline = performance.now() + 1_500;
  let unreleased = pending();
  while (unreleased.length && performance.now() < deadline) {
    await delay(15);
    unreleased = pending();
  }
  return { unreleased, at: performance.now() };
}

async function observe(steps, driver) {
  const server = await peer();
  const proxyFrom = proxyEvents.length;
  if (proxy) targets.set(authority, { host: "127.0.0.1", port: server.port });
  let arrivals = [];
  if (driver === upstream && steps.some((step) => step.trace_mixed)) {
    arrivalsByPort.set(server.port, (entry) => arrivals.push(entry));
  }
  const runtime = driver(server.port, steps, server.decoded);
  const calls = {};
  try {
    for (const step of steps) {
      arrivals = [];
      proxyStep = step.step;
      server.begin(step, () => runtime.cancel());
      if (step.proxy_refusal) proxy.refuseNext();
      const from = server.requests.length;
      const result = await runtime.command(step);
      const resultAt = proxy ? performance.now() : undefined;
      const released = await server.released();
      const cutoff = proxy && step.cancel ? await tunnelCutoff(proxyFrom) : undefined;
      if (step.observe_after_ms) await delay(step.observe_after_ms);
      calls[step.step] = { result, requests: server.requests.slice(from), released,
        ...(proxy && { resultAt, cutoff, observedUntil: performance.now() }),
        ...(driver === upstream && step.trace_mixed && { arrivals }) };
    }
    const end = { step: "final-cleanup", op: "cleanup", session: null };
    proxyStep = end.step;
    server.begin(end);
    const from = server.requests.length;
    const finalCleanup = await runtime.command(end);
    const allSocketsReleased = await server.confirmCloses() !== null;
    const finalCutoff = proxy && await tunnelCutoff(proxyFrom);
    assert.deepEqual(server.faults, []);
    return { calls, finalCleanup, allSocketsReleased, closes: server.closes.slice(),
      ...(proxy && { proxyEvents: proxyEvents.slice(proxyFrom), finalCutoff }),
      held: server.held.slice(), cleanupRequests: server.requests.slice(from) };
  } finally {
    arrivalsByPort.delete(server.port);
    try {
      await runtime.finish();
    } finally {
      await server.finish();
      targets.delete(authority);
    }
  }
}

const report = {};
try {
  for (const [name, steps] of Object.entries(cases)) {
    console.error(`observe ${name}`);
    const scoped = steps.map((step) => step.session ? { ...step, session: `${name}-${step.session}` } : step);
    report[name] = { pi: await observe(scoped, upstream) };
    if (candidate !== "-") report[name].rust = await observe(scoped, rust);
  }
  console.log(JSON.stringify(report));
} finally {
  await proxy?.finish();
}
