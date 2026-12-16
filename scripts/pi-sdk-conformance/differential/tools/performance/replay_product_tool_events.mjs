// Pair the actual product streams on a loopback Responses peer.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { once } from "node:events";
import { mkdir, readFile, writeFile } from "node:fs/promises";
import { createServer } from "node:http";
import { join, resolve } from "node:path";
import { createInterface } from "node:readline";
import { pathToFileURL } from "node:url";
import { zstdDecompressSync } from "node:zlib";
import { encodeArgumentFrame, interleavedResponses } from "../tool_arguments_q05_frames.mjs";
import { responseFrames } from "../wire_q05_frames.mjs";

const [settings, dest] = process.argv.slice(2).map(value => resolve(value));
const cfg = JSON.parse(await readFile(settings, "utf8"));
const { WebSocketServer } = await import(pathToFileURL(resolve(cfg.ws)));
const modes = ["pi-json", "opi-json", "opi-compact", "pi-rpc", "opi-rpc"];
const variants = cfg.variants ?? modes;
assert.ok(variants.every(variant => modes.includes(variant)), "unknown product replay variant");
const azureKey = "fixture-product-events";
const openaiKey = "sk-fixture-product-events";
const account = "fixture-product-events";
const claims = Buffer.from(JSON.stringify({ "https://api.openai.com/auth": { chatgpt_account_id: account } }));
const access = "fixture." + claims.toString("base64url") + ".fixture";
const prompt = "record the fixture";
const canary = "fixture-protected-api-key";
const hash = value => createHash("sha256").update(value).digest("hex");
const split = text => text.match(/[\s\S]{1,1024}/g);
const now = () => process.hrtime.bigint();
const toNs = (end, start) => Number(end - start);

function input(route, size) {
  const source = 'plain "fixture" with \\ escapes. ☺\n'.repeat(Math.ceil(size / 20)).slice(0, size);
  const args = { path: "memory", content: source, api_key: canary };
  const mixed = interleavedResponses(route, split(JSON.stringify(args)), split(source), true);
  const order = mixed.filter(f => f.type === "response.output_item.added").map(f => ["start", f.output_index]);
  for (const { type: kind, output_index: index } of mixed.slice(3)) {
    if (kind.endsWith(".delta") || kind === "response.custom_tool_call_input.done") order.push(["delta", index]);
    if (kind === "response.output_item.done") order.push(["end", index]);
  }
  const tail = responseFrames(route, ["received"], "text", { responseId: "second" });
  return { order, source, args, mixed, tail };
}

function launchSpec(work, addr, route, variant) {
  const isPi = variant.startsWith("pi-");
  const mode = variant.split("-").at(-1);
  const usesReplay = !isPi && route.codex;
  const config = join(work, "config.toml");
  const home = join(work, "home");
  const origin = "http://" + addr;
  const env = Object.fromEntries(Object.entries(process.env).filter(([name]) =>
    /^(path|pathext|systemroot|windir|systemdrive|dbus_session_bus_address|lang|ld_library_path|tmpdir|tz)$/i.test(name)));
  Object.assign(env, {
    HOME: home, USERPROFILE: home, APPDATA: home, LOCALAPPDATA: home, XDG_CONFIG_HOME: home,
    TMP: home, TEMP: home, PI_CODING_AGENT_DIR: join(home, "pi"), OPI_SESSIONS_DIR: join(home, "sessions"),
    PI_TELEMETRY: "0", PI_SKIP_VERSION_CHECK: "1",
    HTTP_PROXY: "http://127.0.0.1:1", HTTPS_PROXY: "http://127.0.0.1:1", ALL_PROXY: "http://127.0.0.1:1",
    NO_PROXY: "127.0.0.1", no_proxy: "127.0.0.1",
  });
  if (cfg.profile) env.OPI_PRODUCT_TOOL_TIMING = join(work, "timing.jsonl");
  const model = route.provider + ":" + route.model;
  const command = isPi ? [...cfg.pi, "--mode", mode, "--provider", route.provider, "--model", route.model,
    "--no-extensions", "--no-skills", "--no-prompt-templates", "--no-themes", "--no-context-files", "--no-mcp",
    "--no-tools", "--no-session", "--thinking", "off"] : usesReplay ? [...cfg.codex,
    "product_tool_events_replay::observe_product_tool_events", "--exact", "--ignored", "--nocapture", "--quiet"]
    : [...cfg.opi, "--config", config, "--model", model, "--no-trust", "--no-tools", "--offline",
      ...(mode === "rpc" ? ["--rpc"] : mode === "compact" ? ["--json", "--json-compact"] : ["--json"])];
  if (mode !== "rpc" && !usesReplay) command.push(prompt);
  if (usesReplay) {
    Object.assign(env, {
      OPI_PRODUCT_TOOL_PEER: addr, OPI_PRODUCT_TOOL_ROOT: work, OPI_PRODUCT_TOOL_MODEL: route.model,
      OPI_PRODUCT_TOOL_MODE: mode, OPI_PRODUCT_TOOL_ACCESS: access,
    });
  }
  if (route.provider === "azure") {
    env.AZURE_OPENAI_BASE_URL = origin + "/openai/v1";
    env.AZURE_OPENAI_API_KEY = azureKey;
  } else if (route.provider === "openai") {
    env.OPENAI_API_KEY = openaiKey;
  }
  return { isPi, mode, usesReplay, config, home, origin, env, command };
}

async function run(work, route, variant, fixture) {
  const requests = [];
  const upgrades = [];
  const sockets = new Set();
  let first, peerError;
  const family = route.codex ? "codex" : route.provider;
  function checkAuth(request, upgrade = false) {
    if (route.codex) {
      assert.equal(request.url, "/backend-api/codex/responses");
      assert.equal(request.headers["chatgpt-account-id"], account);
      assert.ok(request.headers.authorization === "Bearer " + access, "expected synthetic Codex token");
    } else if (route.provider === "azure") {
      assert.match(request.url, /^\/openai\/v1\/responses(?:\?api-version=v1)?$/);
      assert.ok(request.headers["api-key"] === azureKey, "expected synthetic Azure key");
    } else {
      assert.equal(request.url, "/v1/responses");
      assert.ok(request.headers.authorization === "Bearer " + openaiKey, "expected synthetic OpenAI key");
    }
    if (!upgrade) assert.equal(request.method, "POST");
  }
  function record(kind, request, body) {
    assert.equal(body.model, route.model);
    assert.ok(!body.tools?.length, "no fixture tools are enabled");
    if (kind === "ws") assert.equal(body.type, "response.create");
    const count = requests.push({ kind, path: request.url, model: body.model,
      resultCount: body.input?.filter(item => /_output$/.test(item.type)).length });
    assert.ok(count <= 2);
    if (count === 1) first = now();
    return count;
  }
  const sse = fixture.mixed.map(frame => encodeArgumentFrame(route, frame)).join("");
  const peer = createServer(async (request, response) => {
    try {
      checkAuth(request);
      assert.notEqual(route.transport, "websocket");
      const parts = [];
      for await (const bytes of request) parts.push(bytes);
      const raw = Buffer.concat(parts);
      const decoded = request.headers["content-encoding"] === "zstd" ? zstdDecompressSync(raw) : raw;
      const count = record("sse", request, JSON.parse(decoded));
      response.writeHead(200, { "content-type": "text/event-stream", connection: "close" })
        .end(count === 1 ? sse : fixture.tail.body);
    } catch (error) {
      peerError = error;
      response.destroy();
    }
  });
  const wss = new WebSocketServer({ noServer: true });
  peer.on("upgrade", (request, socket, head) => {
    try {
      checkAuth(request, true);
      sockets.add(socket);
      socket.on("close", () => sockets.delete(socket));
      const accept = route.transport === "websocket";
      upgrades.push({ path: request.url, accepted: accept });
      if (!accept) {
        // The product selects Auto. Reject its upgrade to exercise its SSE leg.
        socket.end("HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        return;
      }
      wss.handleUpgrade(request, socket, head, ws => {
        ws.on("error", error => { peerError = error; });
        ws.on("message", bytes => {
          try {
            const count = record("ws", request, JSON.parse(bytes));
            for (const frame of count === 1 ? fixture.mixed.map(x => JSON.stringify(x)) : fixture.tail.ws) ws.send(frame);
          } catch (error) {
            peerError = error;
            ws.terminate();
          }
        });
      });
    } catch (error) {
      peerError = error;
      socket.destroy();
    }
  });
  peer.listen(0, "127.0.0.1");
  await once(peer, "listening");
  const { isPi, mode, usesReplay, home, origin, env, command, config } =
    launchSpec(work, "127.0.0.1:" + peer.address().port, route, variant);
  const rpc = mode === "rpc";
  try {
    await mkdir(home, { recursive: true });
    const providerConfig = {
      azure: '[providers.azure]\nendpoint = "' + origin + '/openai/v1"\napi_version = "v1"\n',
      openai: '[providers.openai]\nbase_url = "' + origin + '/v1"\n',
    };
    await writeFile(config, providerConfig[route.provider] ?? "");
    if (isPi && route.provider !== "azure") {
      const pi = join(home, "pi");
      await mkdir(pi);
      await writeFile(join(pi, "models.json"), JSON.stringify({
        providers: { [route.provider]: { baseUrl: origin + (route.codex ? "/backend-api" : "/v1") } },
      }));
    }
    if (isPi && route.codex) {
      const pi = join(home, "pi");
      await writeFile(join(pi, "settings.json"), JSON.stringify({ transport: route.transport }));
      await writeFile(join(pi, "auth.json"), JSON.stringify({
        "openai-codex": { type: "oauth", access, refresh: "fixture-refresh", expires: Date.now() + 3600000, accountId: account },
      }));
    }
    const started = now();
    const child = spawn(command[0], command.slice(1), {
      env, cwd: work, timeout: 45000, stdio: [rpc ? "pipe" : "ignore", "pipe", "pipe"],
    });
    const done = once(child, "close");
    let stderr = "";
    child.stderr.setEncoding("utf8").on("data", data => { stderr += data; });
    child.stdin?.on("error", () => {});
    const events = createInterface({ input: child.stdout, crlfDelay: Infinity });
    const lines = [];
    const kinds = [];
    const wireOrder = [];
    const starts = new Map();
    const finals = [];
    const messages = [];
    const executions = new Map();
    const updateBytes = [];
    const previews = [];
    let settled, ack, quit, assistantEndPosition, lastToolEndPosition, header, promptSent;
    function sendPrompt() {
      assert.ok(!promptSent);
      promptSent = true;
      child.stdin.write(JSON.stringify({ type: "prompt", id: "p", message: prompt }) + "\n");
    }
    if (rpc && isPi) sendPrompt();
    try {
      for await (const line of events) {
        if (!line.startsWith("{") && usesReplay) continue;
        const row = JSON.parse(line);
        lines.push(line);
        const event = row.type === "Agent" ? row.event : row;
        kinds.push(event.type);
        if (lines.length === 1) header = row;
        if (row.type === "rpc_ready" && !isPi) sendPrompt();
        if (row.type === "response" && row.id === "p") ack = row.success;
        if (row.type === "response" && row.id === "q") quit = row.success;
        if (["MessageUpdate", "message_update"].includes(event.type)) {
          const inner = event.assistant_event ?? event.assistantMessageEvent;
          const match = /^tool_?call_(start|delta|end)$/.exec(inner.type);
          if (match) {
            const phase = match[1];
            const index = inner.content_index ?? inner.contentIndex;
            wireOrder.push([phase, index]);
            updateBytes.push([phase, Buffer.byteLength(line) + 1]);
            if (phase === "start") {
              assert.ok(!starts.has(index));
              starts.set(index, inner.arguments ?? "");
              assert.equal(inner.tool_name ?? inner.toolName, ["write", "write_grammar"][index]);
            } else if (phase === "delta") {
              assert.ok(starts.has(index));
              const previous = starts.get(index);
              if (!isPi) {
                assert.ok(!("message" in event) && !("partial" in inner));
                const previousBytes = Buffer.from(previous, "utf8");
                assert.ok(Number.isInteger(inner.keep_bytes) && inner.keep_bytes >= 0 && inner.keep_bytes <= previousBytes.length);
                const prefix = new TextDecoder("utf-8", { fatal: true }).decode(previousBytes.subarray(0, inner.keep_bytes));
                const next = prefix + inner.delta;
                starts.set(index, next);
                previews.push([index, Buffer.byteLength(next), hash(next), Buffer.byteLength(inner.delta)]);
              } else {
                starts.set(index, previous + inner.delta);
              }
            } else {
              assert.ok(starts.has(index));
              const tool = inner.tool_call ?? inner.toolCall;
              const final = isPi ? tool.arguments : JSON.parse(tool.arguments);
              const expected = index === 0 ? (isPi ? fixture.args : { ...fixture.args, path: "[REDACTED]", api_key: "[REDACTED]" })
                : { input: fixture.source };
              assert.deepEqual(final, expected);
              const replay = JSON.parse(starts.get(index));
              assert.deepEqual(replay, expected);
              finals.push([index, tool.name, hash(JSON.stringify(final))]);
              starts.delete(index);
              lastToolEndPosition = lines.length;
            }
          }
        }
        if (["MessageEnd", "message_end"].includes(event.type) && event.message.role === "assistant") {
          const tools = event.message.content.filter(block => ["toolCall", "tool_call"].includes(block.type));
          const text = event.message.content.filter(block => block.type === "text").map(block => block.text).join("");
          messages.push({ tools: tools.map(block => (block.tool_call ?? block).name), text });
          if (tools.length) assistantEndPosition = lines.length;
        }
        if (["ToolExecutionStart", "tool_execution_start"].includes(event.type)) {
          const id = event.tool_call_id ?? event.toolCallId;
          assert.ok(id && !executions.has(id) && lines.length > assistantEndPosition);
          executions.set(id, [lines.length]);
        }
        if (["ToolExecutionEnd", "tool_execution_end"].includes(event.type)) {
          const id = event.tool_call_id ?? event.toolCallId;
          assert.equal(executions.get(id)?.length, 1);
          executions.get(id).push(lines.length);
        }
        if (rpc && !settled && (isPi ? event.type === "agent_settled" : row.type === "run_summary")) {
          settled = now();
          if (!isPi) child.stdin.write('{"type":"quit","id":"q"}\n');
          child.stdin.end();
        }
      }
      const [exit, signal] = await done;
      const ended = now();
      const stdout = lines.join("\n") + "\n";
      const result = {
        family, route: route.transport, variant, command, exit, signal, requests, upgrades, kinds, wireOrder, finals, previews,
        executions: [...executions.values()],
        stdoutBytes: Buffer.byteLength(stdout), stdoutSha256: hash(stdout),
        toolDeltaBytes: updateBytes.filter(([kind]) => kind === "delta").reduce((sum, [, bytes]) => sum + bytes, 0),
        firstRequestToTerminalNs: first && toNs(settled ?? ended, first), totalNs: toNs(ended, started),
        assistantEndPosition, lastToolEndPosition,
      };
      await writeFile(join(work, "stdout.ndjson"), stdout);
      await writeFile(join(work, "stderr.txt"), stderr);
      await writeFile(join(work, "result.json"), JSON.stringify(result, null, 2) + "\n");
      if (peerError) throw peerError;
      assert.equal(exit, 0, stderr);
      assert.equal(requests.length, 2);
      assert.equal(requests[0].resultCount, 0);
      assert.equal(requests[1].resultCount, 2);
      assert.deepEqual(messages, [{ tools: ["write", "write_grammar"], text: "" }, { tools: [], text: "received" }]);
      assert.equal(executions.size, 2);
      assert.ok([...executions.values()].every(([start, end]) => start < end));
      if (rpc) assert.ok(ack && settled);
      if (rpc && !isPi) assert.ok(quit);
      if (!isPi) {
        assert.equal(header.type, rpc ? "rpc_ready" : "session_header");
        assert.equal(header.schema_version, 3);
        assert.equal(header.event_version, rpc ? 3 : undefined);
        assert.ok(!stdout.includes(canary));
      }
      assert.deepEqual(wireOrder, fixture.order);
      assert.ok(lastToolEndPosition < assistantEndPosition);
      assert.equal(starts.size, 0);
      if (!isPi) assert.ok(previews.some(([index, length]) => index === 1 && length > 100 && length < fixture.source.length));
      if (route.transport === "websocket") assert.equal(upgrades.filter(u => u.accepted).length, 1);
      if (route.transport === "sse" && route.codex && !isPi) assert.ok(upgrades.some(u => !u.accepted));
      return result;
    } catch (error) {
      await writeFile(join(work, "failed.stdout"), lines.join("\n"));
      await writeFile(join(work, "failed.stderr"), stderr);
      throw error;
    } finally {
      if (child.exitCode === null && child.signalCode === null) child.kill();
      events.close();
    }
  } finally {
    for (const ws of wss.clients) ws.terminate();
    wss.close();
    for (const socket of sockets) socket.destroy();
    peer.closeAllConnections();
    await new Promise(resolve => peer.close(resolve));
  }
}

await mkdir(dest);
await writeFile(join(dest, "input.json"), JSON.stringify({ ...cfg, node: process.version, platform: process.platform }, null, 2));
const results = [];
const providers = new Map([
  ["azure", "azure"], ["openai", "openai"], ["codex-sse", "openai-codex"], ["codex-websocket", "openai-codex"],
]);
for (const name of cfg.routes ?? ["azure", "codex-sse", "codex-websocket"]) {
  const provider = providers.get(name);
  assert.ok(provider, "unknown replay route " + name);
  const codex = provider === "openai-codex";
  const route = { codex, family: "responses", provider,
    model: codex ? "gpt-5.6-luna" : "gpt-4o", transport: name.endsWith("websocket") ? "websocket" : "sse" };
  for (const size of cfg.sizes ?? [25000, 250000]) {
    const fixture = input(route, size);
    for (let round = 0; round < (cfg.repetitions ?? 3); round++) {
      const modes = round % 2 === 0 ? variants : [...variants].reverse();
      for (const variant of modes) {
        const work = join(dest, [name, size, round + 1, variant].join("-"));
        const row = await run(work, route, variant, fixture);
        console.log(name, size, round + 1, variant, row.wireOrder.filter(([phase]) => phase === "delta").length, row.stdoutBytes);
        results.push({ ...row, size, round: round + 1, work: work.slice(dest.length + 1) });
      }
    }
  }
}
await writeFile(join(dest, "report.json"), JSON.stringify(results, null, 2) + "\n");
