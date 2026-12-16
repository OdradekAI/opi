import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { randomUUID } from "node:crypto";
import { once } from "node:events";
import { mkdir, readFile, writeFile } from "node:fs/promises";
import { createServer } from "node:https";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { setTimeout as delay } from "node:timers/promises";
import { pathToFileURL } from "node:url";
import { zstdDecompressSync } from "node:zlib";

import { connectProxy } from "../codex_connect_proxy.mjs";

const [mode, install, candidate, scratch, input, proxyPort] = process.argv.slice(2);
const product = "node_modules/@earendil-works/pi-coding-agent/dist";
const sdk = "node_modules/@earendil-works/pi-ai/dist";
const load = (file) => import(pathToFileURL(join(install, file)).href);
const codex = "openai-codex";
const modelId = "gpt-5.6-luna";
const prompt = "Reply with only the word OK.";
const longPrompt = "Write 30 numbered lines, each containing a color followed by a fruit.";
const chatTarget = "chatgpt.com:443";
const authTarget = "auth.openai.com:443";
const chatPath = "/backend-api/codex/responses";
const authPath = "/oauth/token";
const clientId = "app_EMoamEEZ73f0CkXaXp7hrann";
const visibleRaw = new Set(["response.created", "response.in_progress", "response.output_item.added",
  "response.content_part.added", "response.output_text.delta", "response.output_text.done",
  "response.content_part.done", "response.output_item.done", "response.completed", "response.done",
  "response.failed", "error"]);
const [{ AuthStorage }, dispatcher, ai, { openaiCodexProvider }] = await Promise.all([
  load(`${product}/core/auth-storage.js`), load(`${product}/core/http-dispatcher.js`),
  load(`${sdk}/index.js`), load(`${sdk}/providers/openai-codex.js`),
]);

function childEnvironment(extra) {
  const env = Object.fromEntries(["PATH", "SystemRoot", "WINDIR", "TEMP", "TMP", "TMPDIR"]
    .filter((key) => process.env[key] !== undefined).map((key) => [key, process.env[key]]));
  return { ...env, ...extra };
}

function rust(profileRoot, extra) {
  const label = "provider_factory::pi_codex_replay::observe_saved_codex";
  const child = spawn(candidate, ["--ignored", "--exact", label, "--nocapture"], {
    env: childEnvironment({ OPI_CODEX_PROFILE_ROOT: profileRoot, ...extra }),
    stdio: ["pipe", "pipe", "pipe"], windowsHide: true,
  });
  const lines = createInterface({ input: child.stdout })[Symbol.asyncIterator]();
  let errors = "";
  const panicked = Promise.withResolvers();
  child.stderr.on("data", (chunk) => {
    if (mode === "fixture") errors += chunk;
    if (chunk.toString().includes("panicked at")) panicked.resolve(null);
  });
  child.stdin.on("error", () => {});
  const exited = once(child, "close");
  async function read() {
    while (true) {
      const next = await Promise.race([lines.next(), panicked.promise, delay(45_000, null, { ref: false })]);
      assert.ok(next, `Rust observer did not report a result${errors ? `\n${errors}` : ""}`);
      const { value, done } = next;
      assert.ok(!done, `Rust observer stopped before reporting${errors ? `\n${errors}` : ""}`);
      const offset = value.indexOf("CODEX_PROFILE ");
      if (offset >= 0) return JSON.parse(value.slice(offset + "CODEX_PROFILE ".length));
    }
  }
  return {
    read,
    async command(command) { child.stdin.write(`${JSON.stringify(command)}\n`); return read(); },
    async finish() {
      child.stdin.end();
      const [code] = await exited;
      assert.equal(code, 0, errors || "Rust observer exit");
    },
  };
}

function pi(credentials) {
  const models = ai.createModels({ credentials });
  models.setProvider(openaiCodexProvider());
  const model = models.getModel(codex, modelId);
  assert.equal(model.baseUrl, "https://chatgpt.com/backend-api");
  return {
    async command({ step, cancel = false, inputs = [], sse = false }) {
      if (step === "cleanup") return ai.cleanupSessionResources();
      const events = [];
      const callbacks = [];
      let payload = null;
      const controller = new AbortController();
      const context = ai.normalizeContext({ messages: (inputs.length ? inputs : [cancel ? longPrompt : prompt])
        .map((content) => ({ role: "user", content, timestamp: 0 })) });
      const call = models.streamSimple(model, context, {
        transport: sse ? "sse" : "auto", sessionId: step, reasoning: "low", cacheRetention: "short", maxRetries: 0,
        signal: AbortSignal.any([controller.signal, AbortSignal.timeout(35_000)]),
        onPayload(body) {
          callbacks.push("payload");
          payload = Object.fromEntries(["model", "store", "stream", "input", "max_output_tokens"]
            .map((key) => [key, body[key] ?? null]));
        },
        onResponse({ status }) { callbacks.push(`response:${status}`); },
        onProviderStreamEvent(event) { if (visibleRaw.has(event.type)) callbacks.push(`raw:${event.type}`); },
      });
      for await (const event of call) {
        events.push(event.type);
        if (cancel && event.type === "text_delta") controller.abort();
      }
      const result = await call.result();
      const text = result.content.filter(({ type }) => type === "text").map(({ text }) => text).join("");
      return { events, callbacks, payload, stop: result.stopReason, ok: text.trim() === "OK",
        textPresent: text.length > 0, cause: result.stopReason === "aborted" ? "cancelled" : null };
    },
    async finish() { ai.cleanupSessionResources(); },
  };
}

const claims = Buffer.from(JSON.stringify({
  "https://api.openai.com/auth": { chatgpt_account_id: "fixture-codex" },
})).toString("base64url");
const fixtureAccess = (kind) => `fixture.${claims}.${kind}`;

async function localOrigin(directory) {
  const requests = [];
  const faults = [];
  const { WebSocketServer } = await load("node_modules/ws/wrapper.mjs");
  const wss = new WebSocketServer({ noServer: true });
  const { completion: frames } = JSON.parse(await readFile(new URL(
    "../../../../../crates/opi-ai/tests/data/codex-connection-limit.json", import.meta.url,
  )));
  for (const frame of frames) {
    if (frame.delta) frame.delta = "OK";
    if (frame.item?.content[0]) frame.item.content[0].text = "OK";
    if (frame.response?.model) frame.response.model = modelId;
  }
  const options = { cert: await readFile(join(directory, "origin.pem")), key: await readFile(join(directory, "origin-key.pem")) };
  const server = createServer(options, async (request, response) => {
    try {
      if (request.headers.host === "chatgpt.com") {
        assert.equal(request.url, chatPath);
        assert.equal(request.method, "POST");
        assert.equal(request.headers["chatgpt-account-id"], "fixture-codex");
        assert.equal(request.headers.authorization, `Bearer ${fixtureAccess("old")}`);
        const body = [];
        for await (const chunk of request) body.push(chunk);
        const data = Buffer.concat(body);
        const parsed = JSON.parse(request.headers["content-encoding"] === "zstd" ? zstdDecompressSync(data) : data);
        requests.push({ kind: "post", path: request.url, body: parsed, accountVerified: true, access: "old" });
        response.writeHead(200, { "content-type": "text/event-stream", connection: "close" });
        response.write(frames.slice(0, 3).map((frame) => `data: ${JSON.stringify(frame)}\n\n`).join(""));
        await delay(20);
        response.end(frames.slice(3).map((frame) => `data: ${JSON.stringify(frame)}\n\n`).join("") + "data: [DONE]\n\n");
        return;
      }
      assert.equal(request.headers.host, "auth.openai.com");
      assert.equal(request.url, authPath);
      assert.equal(request.method, "POST");
      assert.match(request.headers["content-type"], /^application\/x-www-form-urlencoded/);
      assert.equal(request.headers.authorization, undefined);
      let form = "";
      for await (const chunk of request) form += chunk;
      const fields = Object.fromEntries(new URLSearchParams(form));
      assert.equal(fields.client_id, clientId);
      assert.equal(fields.grant_type, "refresh_token");
      const revoked = fields.refresh_token === "fixture-revoked";
      assert.ok(revoked || fields.refresh_token === "fixture-refresh-old");
      requests.push({ kind: "refresh", path: request.url, fields, status: revoked ? 401 : 200 });
      response.writeHead(revoked ? 401 : 200, { "content-type": "application/json", connection: "close" });
      response.end(JSON.stringify(revoked ? { error: "invalid_grant" } : {
        access_token: fixtureAccess("new"), refresh_token: "fixture-refresh-new", expires_in: 3_600,
      }));
    } catch (error) {
      faults.push(String(error));
      response.writeHead(500, { connection: "close" }).end();
    }
  });
  server.on("upgrade", (request, socket, head) => {
    try {
      assert.equal(request.headers.host, "chatgpt.com");
      assert.equal(request.url, chatPath);
      const identity = request.headers["chatgpt-account-id"];
      const grant = request.headers.authorization;
      assert.equal(identity, "fixture-codex");
      assert.ok(["old", "new"].some((access) => grant === `Bearer ${fixtureAccess(access)}`));
      requests.push({ kind: "upgrade", path: request.url, accountVerified: true,
        access: grant.endsWith(".new") ? "new" : "old" });
      wss.handleUpgrade(request, socket, head, (ws) => {
        ws.on("error", (error) => faults.push(String(error)));
        ws.on("message", (bytes) => {
          requests.push({ kind: "create", body: JSON.parse(bytes.toString()) });
          for (const frame of frames) ws.send(JSON.stringify(frame));
        });
      });
    } catch (error) {
      faults.push(String(error));
      socket.destroy();
    }
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  return { requests, faults, port: server.address().port,
    async finish() {
      for (const ws of wss.clients) ws.terminate();
      wss.close();
      server.closeAllConnections();
      await new Promise((done) => server.close(done));
    },
  };
}

async function fixture() {
  const origin = await localOrigin(input);
  const target = { host: "127.0.0.1", port: origin.port };
  const proxy = await connectProxy(new Map([[authTarget, target], [chatTarget, target]]));
  const report = {};
  try {
    for (const [scenario, offset] of [["valid", 3_600_000], ["expired", -10_000], ["near-expiry", 120_000], ["revoked", -10_000], ["proxy-refusal", 3_600_000]]) {
      const selected = { defaultProvider: codex, defaultModel: modelId, httpProxy: proxy.url };
      const auth = { [codex]: { type: "oauth", access: fixtureAccess("old"), expires: Date.now() + offset,
        accountId: "fixture-codex", refresh: scenario === "revoked" ? "fixture-revoked" : "fixture-refresh-old" } };
      const pair = {};
      for (const side of ["pi", "rust"]) {
        const root = join(scratch, scenario, side);
        const authFile = join(root, "pi/auth.json");
        const source = JSON.stringify(auth);
        for (const name of ["pi", "opi", "synthetic-keychain"]) await mkdir(join(root, name), { recursive: true });
        await writeFile(authFile, source);
        await writeFile(join(root, "pi/settings.json"), JSON.stringify(selected));
        if (side === "pi") {
          const saved = JSON.parse(await readFile(join(root, "pi/settings.json"), "utf8"));
          dispatcher.applyHttpProxySettings(saved.httpProxy);
          dispatcher.configureHttpDispatcher();
        }
        const passes = ["revoked", "proxy-refusal"].includes(scenario) ? ["first"] : ["first", "reopened"];
        const rows = {};
        for (const phase of passes) {
          const firstRequest = origin.requests.length;
          const firstConnect = proxy.records.length;
          const runtime = side === "pi" ? pi(AuthStorage.create(authFile)) : rust(root, {
            OPI_CODEX_PROFILE_MODE: "fixture", OPI_CODEX_PROFILE_CA: join(input, "ca.pem"),
          });
          try {
            if (side === "rust") assert.deepEqual(await runtime.read(), { selected: modelId, stored: true });
            assert.equal(origin.requests.length, firstRequest, "offline startup sends no request");
            if (scenario === "proxy-refusal") proxy.refuseNext();
            const result = await runtime.command({ step: `profile-${scenario}-${phase}` });
            const cleanup = await runtime.command({ step: "cleanup" });
            assert.ok(!cleanup?.incomplete, "controlled peer must acknowledge Close");
            await proxy.released();
            rows[phase] = { result, requests: origin.requests.slice(firstRequest), tunnels: proxy.records.slice(firstConnect) };
          } finally {
            await runtime.finish();
          }
        }
        pair[side] = { rows, sourceUnchanged: source === await readFile(authFile, "utf8") };
      }
      report[scenario] = pair;
    }
    assert.deepEqual(origin.faults, []);
  } finally {
    await proxy.finish();
    await origin.finish();
  }
  return report;
}

function compareFixture(report) {
  for (const [name, pair] of Object.entries(report)) {
    const rotates = ["expired", "near-expiry"].includes(name);
    assert.ok(pair.rust.sourceUnchanged);
    assert.equal(pair.pi.sourceUnchanged, !rotates);
    for (const [phase, sample] of Object.entries(pair.pi.rows)) {
      const candidate = pair.rust.rows[phase];
      const rejected = name === "revoked";
      const fallback = name === "proxy-refusal";
      const exchanged = (rotates && phase === "first") || rejected;
      const expected = rejected ? ["refresh"] : fallback ? ["post"] : [...(exchanged ? ["refresh"] : []), "upgrade", "create"];
      for (const row of [sample, candidate]) {
        assert.deepEqual(row.requests.map(({ kind }) => kind), expected);
        assert.deepEqual(row.tunnels.map(({ authority }) => authority),
          [...(exchanged ? [authTarget] : []), ...(fallback ? [chatTarget] : []), ...(rejected ? [] : [chatTarget])]);
        assert.deepEqual(row.tunnels.map(({ status }) => status), fallback ? [503, 200] : row.tunnels.map(() => 200));
        assert.ok(row.tunnels.every(({ closed, status, originCredentialsAtProxy }) => (status === 503 || closed) && !originCredentialsAtProxy));
        if (rejected) assert.deepEqual([row.result.events, row.result.callbacks], [["error"], []]);
        else {
          assert.equal(row.requests.find(({ kind }) => kind === (fallback ? "post" : "upgrade")).access, rotates ? "new" : "old");
          assert.deepEqual(row.result.events, ["start", "text_start", "text_delta", "text_end", "done"]);
          assert.equal(row.result.stop, "stop");
          assert.equal(row.result.ok, true);
        }
      }
      assert.deepEqual(candidate.requests, sample.requests);
      assert.deepEqual(candidate.result.events, sample.result.events);
      assert.deepEqual(candidate.result.callbacks, sample.result.callbacks);
      assert.deepEqual(candidate.result.payload, sample.result.payload);
    }
  }
}

function liveFault(step, error) {
  const location = /(?:observe_codex_profile|codex_connect_proxy)\.mjs:\d+:\d+/.exec(error?.stack ?? "");
  return { step, kind: error?.name ?? "Error", location: location?.[0] ?? null };
}

async function live() {
  const port = Number(proxyPort);
  assert.ok(process.env.OPI_CODEX_LIVE === "1" && Number.isInteger(port) && port > 0 && port < 65536);
  assert.ok(process.env.NODE_EXTRA_CA_CERTS === undefined && process.env.NODE_TLS_REJECT_UNAUTHORIZED === undefined);
  const before = await readFile(input);
  const access = JSON.parse(before).tokens?.access_token;
  assert.ok(typeof access === "string" && access.includes("."), "saved Codex access unavailable");
  const claims = JSON.parse(Buffer.from(access.split(".")[1], "base64url"));
  const expires = claims.exp;
  assert.ok(Number.isInteger(expires) && expires * 1_000 > Date.now() + 900_000, "saved access needs a fresh login before this probe");
  assert.ok(claims["https://api.openai.com/auth"]?.chatgpt_account_id, "saved access has no Codex account claim");
  const proxy = await connectProxy(new Map([[chatTarget, { through: { host: "127.0.0.1", port } }]]));
  const report = {};
  try {
    dispatcher.applyHttpProxySettings(proxy.url);
    dispatcher.configureHttpDispatcher();
    for (const side of ["pi", "rust"]) {
      const from = proxy.records.length;
      const rows = {};
      report[side] = { rows };
      const runtime = side === "pi" ? pi(AuthStorage.inMemory({ [codex]: {
        type: "oauth", access, expires: expires * 1_000, refresh: "refresh-disabled-for-live-probe",
      } })) : rust(scratch, { OPI_CODEX_PROFILE_MODE: "live-access-only", HTTPS_PROXY: proxy.url });
      const key = `opi-migration-${randomUUID()}`;
      let stage = "startup";
      const submit = async (phase, options = {}) => {
        stage = phase;
        const mark = proxy.records.length;
        const result = await runtime.command({ step: key, ...options });
        rows[phase] = { result, connects: proxy.records.slice(mark).map(({ status, upstreamStatus }) => ({ status, upstreamStatus })) };
        return result;
      };
      try {
        if (side === "rust") {
          assert.deepEqual(await runtime.command({ access, expires }), { selected: modelId, stored: true });
        }
        const first = await submit("first");
        if (first.ok && !first.callbacks.some((name) => name.startsWith("response:"))) {
          await submit("reuse", { inputs: [prompt, prompt] });
          stage = "drop-for-reconnect";
          const active = proxy.records.slice(from).findLast(({ status, closed }) => status === 200 && !closed);
          report[side].droppedForReconnect = Boolean(active);
          if (active) proxy.drop(active);
          await delay(300);
          await submit("reconnect");
          stage = "reconnect-cleanup";
          report[side].reconnectCleanup = await runtime.command({ step: "cleanup" }) ?? null;
          const closeStarted = performance.now();
          await proxy.released(35_000);
          report[side].reconnectCloseWaitMs = Math.round(performance.now() - closeStarted);
          await submit("cancel", { step: `${key}-cancel`, cancel: true });
          stage = "cancel-cleanup";
          report[side].cancelCleanup = await runtime.command({ step: "cleanup" }) ?? null;
          const cancelCloseStarted = performance.now();
          await proxy.released(35_000);
          report[side].cancelTunnelReleased = true;
          report[side].cancelCloseWaitMs = Math.round(performance.now() - cancelCloseStarted);
          proxy.refuseNext();
          await submit("fallback", { step: `${key}-fallback` });
        }
        stage = "last-cleanup";
        report[side].lastCleanup = await runtime.command({ step: "cleanup" }) ?? null;
      } catch (error) {
        report[side].failure = liveFault(stage, error);
      } finally {
        try {
          await runtime.finish();
          // Closing the Pi dispatcher below only affects this isolated process.
          const undici = await load("node_modules/undici/index.js");
          await undici.default.getGlobalDispatcher().destroy();
          await proxy.released();
        } catch (error) {
          report[side].cleanupFailure = liveFault("final-cleanup", error);
        } finally {
          dispatcher.configureHttpDispatcher();
        }
      }
      report[side].tunnels = proxy.records.slice(from);
    }
  } finally {
    await proxy.finish();
    report.sourceUnchanged = before.equals(await readFile(input));
  }
  return report;
}

assert.ok(["fixture", "live"].includes(mode) && install && candidate && scratch && input);
if (mode === "fixture") {
  const report = await fixture();
  console.log(JSON.stringify(report));
  compareFixture(report);
} else {
  try {
    console.log(JSON.stringify(await live()));
  } catch (error) {
    console.log(JSON.stringify({ startupFailure: liveFault("live-startup", error) }));
    process.exitCode = 1;
  }
}
