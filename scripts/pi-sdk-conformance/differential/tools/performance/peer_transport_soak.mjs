import assert from "node:assert/strict";
import { once } from "node:events";
import { readFileSync } from "node:fs";
import { createServer } from "node:http";
import { createSecureServer } from "node:http2";
import { createInterface } from "node:readline";
import { resolve } from "node:path";
import { delay, emit, text } from "./transport_soak_common.mjs";
import { pathToFileURL } from "node:url";
import { zstdDecompressSync } from "node:zlib";
import { responseFrames } from "../wire_q05_frames.mjs";

const [install, cert, key] = process.argv.slice(2);
const { WebSocketServer } = await import(pathToFileURL(resolve(install, "node_modules/ws/wrapper.mjs")));
const upgrades = new WebSocketServer({ noServer: true });
const sockets = new Set();
let batch;

function validate(request, body, kind) {
  const { route, keys } = batch;
  assert.equal(request.url, route.path);
  assert.equal(request.method, kind === "upgrade" ? "GET" : "POST");
  assert.equal(request.httpVersion, route.http2 ? "2.0" : "1.1");
  const { headers } = request;
  if (route.auth === "sigv4") {
    assert.match(headers.authorization, /^AWS4-HMAC-SHA256 Credential=Q05FIXTUREACCESS\/\d{8}\/us-west-2\/bedrock\/aws4_request,\s*SignedHeaders=(?::authority;)?[\w;-]+,\s*Signature=[\da-f]{64}$/);
    assert.equal(headers["x-amz-security-token"], "q05-fixture-session");
  } else if (route.auth === "bearer" || route.auth === "codex") {
    assert.equal(headers.authorization, `Bearer ${route.key}`);
    if (route.auth === "codex") assert.equal(headers["chatgpt-account-id"], "acct-q05");
  } else {
    assert.equal(headers[route.auth], route.key);
  }
  const { model, family, api } = route;
  let key;
  let limit;
  if (family === "google") {
    key = body.contents[0].parts[0].text;
    limit = body.generationConfig.maxOutputTokens;
  } else if (family === "bedrock") {
    assert.equal(body.messages[0].content.length, 1);
    key = body.messages[0].content[0].text;
    limit = body.inferenceConfig.maxTokens;
  } else {
    assert.equal(body.model, model);
    const [record] = body.context?.messages ?? body.messages ?? body.input;
    assert.equal(record.role, "user");
    key = typeof record.content === "string" ? record.content : record.content[0].text;
    if (typeof record.content === "object") assert.equal(record.content.length, 1);
    limit = body.options?.maxTokens ?? body.max_tokens ?? body.max_completion_tokens ?? body.max_output_tokens;
    if (api === "pi-messages") assert.equal(body.options.cacheRetention, "none");
    else assert.equal(body.stream, true);
    for (const field of ["previous_response_id", "tools"]) {
      assert.ok(body[field] === undefined || body[field]?.length === 0, field);
    }
    if (body.prompt_cache_key !== undefined) {
      assert.equal(api, "azure-openai-responses");
      assert.equal(body.prompt_cache_key, key.slice(0, 64));
    }
  }
  assert.equal(limit, batch.max_tokens);
  if (kind === "upgrade") assert.equal(body.type, "response.create");
  if (headers["x-opi-fixture-session"] !== undefined) {
    assert.equal(headers["x-opi-fixture-session"], key);
    batch.keyHeaders++;
  }
  assert.ok(keys.delete(key), `unexpected or repeated payload ${key}`);
  if (key.endsWith("/0")) {
    batch.first = { kind, method: request.method, path: request.url, body, key, http_version: request.httpVersion,
      headers: Object.fromEntries(Object.entries(headers).filter(([name]) =>
        ["authorization", "x-amz-security-token", "api-key", "x-goog-api-key", "x-api-key",
          "chatgpt-account-id", "content-encoding", "anthropic-version", "x-opi-fixture-session"].includes(name))) };
  }
  return key;
}

function reply(key) {
  const length = batch.mode === "normal" || batch.mode === "stop" || batch.mode === "unread" ? batch.text_chunks : 1;
  const workload = batch.mode === "cancel" || batch.mode === "error" ? batch.mode : "text";
  const chunks = Array.from({ length }, (_, index) => text(key, index));
  return responseFrames(batch.route, chunks, workload);
}

function trackRelease(current, emitter, interrupted) {
  current.open++;
  current.peak = Math.max(current.peak, current.open);
  emitter.once("close", () => {
    current.open--;
    current.released++;
    if (interrupted()) current.interrupted++;
  });
}

async function answer(request, response) {
  const current = batch;
  assert.ok(current && !current.ws);
  const parts = [];
  for await (const part of request) parts.push(part);
  let bytes = Buffer.concat(parts);
  const encoding = request.headers["content-encoding"];
  if (encoding !== undefined) {
    assert.equal(encoding, "zstd");
    bytes = zstdDecompressSync(bytes);
  }
  const key = validate(request, JSON.parse(bytes), "http");
  const result = reply(key);
  response.writeHead(200, { "content-type": result.contentType,
    ...(current.route.http2 ? {} : { connection: "close" }), ...result.headers });
  if (current.route.http2) {
    const stream = response.stream;
    trackRelease(current, stream, () => {
      if (current.mode !== "cancel") return false;
      // The peer leaves the stream open in this mode. Node may mark the
      // response finished when a remote HTTP/2 reset closes its stream.
      current.resets[stream.rstCode] = (current.resets[stream.rstCode] ?? 0) + 1;
      return true;
    });
  } else {
    trackRelease(current, response, () => !response.writableFinished);
  }
  if (current.mode === "cancel") response.write(result.body);
  else response.end(result.body);
}

function fault(error) {
  if (!batch) throw error;
  process.stderr.write(`${error.stack ?? error}\n`);
  batch.faults.push(String(error));
}

const handle = (req, res) => answer(req, res).catch((error) => {
  fault(error);
  res.destroy();
});
const server = cert ? createSecureServer({ cert: readFileSync(cert), key: readFileSync(key) }, handle) : createServer(handle);
if (cert) server.on("session", (session) => session.setTimeout(200, () => session.close()));
server.on("connection", (socket) => {
  sockets.add(socket);
  socket.once("close", () => sockets.delete(socket));
});
server.on("upgrade", (req, socket, head) => {
  const current = batch;
  if (current?.route.transport === "auto") {
    current.rejected++;
    socket.end("HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    return;
  }
  if (!current?.ws) {
    fault(new Error("unexpected WebSocket upgrade"));
    socket.destroy();
    return;
  }
  upgrades.handleUpgrade(req, socket, head, (ws) => {
    current.upgrades++;
    let wrote = false;
    trackRelease(current, ws, () => wrote && current.mode === "cancel");
    ws.on("error", fault);
    ws.on("message", (buffer) => {
      try {
        assert.equal(wrote, false, "fresh unpooled session");
        const key = validate(req, JSON.parse(buffer), "upgrade");
        wrote = true;
        for (const frame of reply(key).ws) ws.send(frame);
      } catch (error) {
        fault(error);
        ws.terminate();
      }
    });
  });
});

server.listen(0, "127.0.0.1");
await once(server, "listening");
emit({ origin: `http${cert ? "s" : ""}://127.0.0.1:${server.address().port}` });
const input = createInterface({ input: process.stdin, crlfDelay: Infinity });
for await (const line of input) {
  const command = JSON.parse(line);
  if (command.op === "prepare") {
    assert.equal(batch, undefined);
    assert.equal(sockets.size, 0);
    batch = { ...command, ws: command.route.transport === "websocket",
      keys: new Set(Array.from({ length: command.count }, (_, i) => `${command.key_prefix}/${i}`)),
      open: 0, released: 0, interrupted: 0, upgrades: 0, rejected: 0, peak: 0, keyHeaders: 0, faults: [], resets: {} };
    emit({ ready: true });
  } else if (command.op === "settle") {
    const deadline = Date.now() + batch.cleanup_deadline_seconds * 1000;
    while ((sockets.size || batch.open) && Date.now() < deadline) await delay(5);
    const { keys, open, released, interrupted, upgrades: accepted, rejected, peak, keyHeaders, faults, first, count, resets } = batch;
    emit({ requests: count - keys.size, open, released, interrupted, upgrades: accepted, rejected, peak, keyHeaders,
      faults, first, resets, sockets: sockets.size });
    batch = undefined;
  } else {
    assert.equal(command.op, "finish");
    assert.equal(sockets.size, 0);
    upgrades.close();
    server.close();
    emit({ finished: true });
    input.close();
    break;
  }
}
