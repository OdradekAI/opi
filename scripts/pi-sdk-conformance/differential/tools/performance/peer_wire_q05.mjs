import assert from "node:assert/strict";
import { once } from "node:events";
import { readFileSync } from "node:fs";
import { createServer } from "node:http";
import { createSecureServer } from "node:http2";
import { hrtime } from "node:process";
import { createInterface } from "node:readline";
import { setTimeout as delay } from "node:timers/promises";
import { resolve } from "node:path";
import { pathToFileURL } from "node:url";
import { zstdDecompressSync } from "node:zlib";
import { responseFrames } from "../wire_q05_frames.mjs";

const [install, cert, key] = process.argv.slice(2);
const { WebSocketServer } = await import(pathToFileURL(resolve(install, "node_modules/ws/wrapper.mjs")));
const websocket = new WebSocketServer({ noServer: true });
const emit = (value) => process.stdout.write(`WIRE_Q05 ${JSON.stringify(value)}\n`);
let active;

function record(batch, kind, request, body, bytes) {
  batch.requests += 1;
  batch.bytes += bytes;
  const { method, url, headers } = request;
  batch.routes[`${kind} ${method} ${url}`] = (batch.routes[`${kind} ${method} ${url}`] ?? 0) + 1;
  if (batch.trace) batch.wire.push({ kind, method, path: url, headers, body, bytes });
}

async function respond(request, response) {
  const batch = active;
  assert.ok(batch && batch.transport !== "websocket", "unexpected SSE or fallback");
  assert.equal(request.httpVersion, cert ? "2.0" : "1.1");
  if (cert) {
    assert.equal(request.stream.session.alpnProtocol, "h2");
    batch.http2 += 1;
  }
  const parts = [];
  for await (const part of request) parts.push(part);
  const bytes = Buffer.concat(parts);
  const encoding = request.headers["content-encoding"];
  assert.ok(encoding === undefined || encoding === "zstd", `unexpected request encoding ${encoding}`);
  const body = batch.trace ? JSON.parse(encoding === "zstd" ? zstdDecompressSync(bytes) : bytes) : null;
  record(batch, "http", request, body, bytes.length);
  const { contentType, headers, body: payload } = batch.reply;
  response.writeHead(200, { "content-type": contentType, ...headers });
  if (batch.cancel) {
    // Confirm peer-observed release, outside the client timing window.
    batch.open += 1;
    (cert ? response.stream : response).once("close", () => {
      if (cert || !response.writableFinished) batch.released += 1;
      batch.open -= 1;
    });
    response.write(payload);
  } else {
    response.end(payload);
  }
}

function fault(error) {
  if (!active) throw error;
  active.faults.push(String(error));
}

const handle = (request, response) => {
  respond(request, response).catch((error) => { fault(error); response.destroy(); });
};
const server = cert ? createSecureServer({ cert: readFileSync(cert), key: readFileSync(key) }, handle)
  : createServer({ keepAliveTimeout: 2500 }, handle);
server.on("upgrade", (request, socket, head) => {
  const batch = active;
  if (batch?.transport !== "websocket") {
    fault(new Error("unexpected upgrade"));
    socket.destroy();
    return;
  }
  batch.upgrades += 1;
  websocket.handleUpgrade(request, socket, head, (ws) => {
    batch.open += 1;
    ws.once("close", () => { batch.open -= 1; batch.released += 1; });
    ws.on("error", fault);
    ws.on("message", (bytes) => {
      try {
        const body = batch.trace ? JSON.parse(bytes) : null;
        record(batch, "upgrade", request, body, bytes.length);
        for (const frame of batch.reply.ws) ws.send(frame);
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
    assert.equal(active, undefined);
    const { route, chunks, workload, trace } = command;
    const reply = responseFrames(route, chunks, workload);
    active = { trace, reply, transport: route.transport, cancel: workload === "cancel",
      requests: 0, released: 0, open: 0, upgrades: 0, bytes: 0, http2: 0, routes: {}, faults: [], wire: [] };
    emit({ prepared: true });
  } else if (command.op === "observed") {
    const deadline = hrtime.bigint() + 5_000_000_000n;
    while (active.open !== 0 && hrtime.bigint() < deadline) await delay(1);
    const { requests, released, open, upgrades, bytes, http2, routes, faults, wire } = active;
    active = undefined;
    emit({ requests, released, open, upgrades, bytes, routes, faults, wire, ...(cert && { http2 }) });
  } else if (command.op === "finish") {
    for (const socket of websocket.clients) socket.terminate();
    websocket.close();
    server.close();
    emit({ finished: true });
    input.close();
    break;
  } else throw new Error(`unknown operation ${command.op}`);
}
