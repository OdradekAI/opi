import assert from "node:assert/strict";
import { once } from "node:events";
import { createServer, request as httpRequest } from "node:http";
import { connect } from "node:net";
import { setTimeout as delay } from "node:timers/promises";

// A byte tunnel for explicit fixture destinations. Only CONNECT metadata is
// recorded. TLS handshake, model requests and OAuth stay inside the tunnel.
export async function connectProxy(targets, originHeaders = ["authorization", "chatgpt-account-id"], trace) {
  const records = [];
  const active = new Map();
  const sockets = new Set();
  let rejectNext = false;
  const server = createServer((_, response) => response.writeHead(405).end());
  server.on("connection", (socket) => {
    sockets.add(socket);
    socket.on("close", () => sockets.delete(socket));
  });
  server.on("connect", (request, client, head) => {
    const target = targets.get(request.url);
    const row = { authority: request.url, status: null, closed: false,
      originCredentialsAtProxy: originHeaders.some(name => Object.hasOwn(request.headers, name)) };
    records.push(row);
    const tunnel = records.length;
    trace?.({ event: "connect", tunnel, method: request.method, authority: request.url,
      host: request.headers.host, originCredentialsAtProxy: row.originCredentialsAtProxy });
    client.on("error", () => active.get(client)?.socket.destroy());
    client.on("close", () => {
      trace?.({ event: "client-close", tunnel });
      active.get(client)?.socket.destroy();
    });
    if (!target || row.originCredentialsAtProxy) {
      row.status = 403;
      trace?.({ event: "refused", tunnel, status: row.status });
      client.end("HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n");
      return;
    }
    if (rejectNext) {
      rejectNext = false;
      row.status = 503;
      trace?.({ event: "refused", tunnel, status: row.status });
      client.end("HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
      return;
    }
    function forward(remote, prefix) {
      if (client.destroyed) {
        remote.destroy();
        return;
      }
      active.set(client, { socket: remote, row });
      remote.on("error", () => client.destroy());
      remote.on("close", () => {
        client.destroy();
        active.delete(client);
        row.closed = true;
        trace?.({ event: "origin-close", tunnel });
      });
      row.status = 200;
      trace?.({ event: "established", tunnel, status: row.status, originPort: remote.localPort });
      client.write("HTTP/1.1 200 Connection Established\r\n\r\n");
      if (head.length) remote.write(head);
      if (prefix?.length) client.write(prefix);
      client.pipe(remote).pipe(client);
    }
    if (target.through) {
      const upstream = httpRequest({ ...target.through, method: "CONNECT", path: request.url,
        headers: { Host: request.url }, agent: false });
      upstream.setTimeout(10_000, () => upstream.destroy());
      upstream.on("error", () => client.destroy());
      upstream.on("connect", (answer, tunnel, prefix) => {
        tunnel.setTimeout(0);
        row.upstreamStatus = answer.statusCode;
        if (answer.statusCode === 200) forward(tunnel, prefix);
        else {
          tunnel.destroy();
          client.destroy();
        }
      });
      upstream.end();
    } else {
      const remote = connect(target);
      remote.once("error", () => client.destroy());
      remote.once("connect", () => forward(remote));
    }
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  return {
    url: `http://127.0.0.1:${server.address().port}`, records,
    refuseNext() { rejectNext = true; },
    drop(row) {
      const tunnel = [...active.values()].find((entry) => entry.row === row);
      assert.ok(tunnel, "selected CONNECT tunnel is already closed");
      tunnel.socket.destroy();
    },
    async released(timeout = 2_000) {
      const deadline = performance.now() + timeout;
      while (active.size && performance.now() < deadline) await delay(20);
      assert.equal(active.size, 0, "CONNECT tunnels still in use");
    },
    async finish() {
      for (const socket of sockets) socket.destroy();
      for (const { socket } of active.values()) socket.destroy();
      await new Promise((done) => server.close(done));
    },
  };
}
