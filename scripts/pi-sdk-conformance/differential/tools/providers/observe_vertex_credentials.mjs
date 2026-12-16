import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { createPublicKey, verify } from "node:crypto";
import { once } from "node:events";
import { mkdir, readFile, writeFile } from "node:fs/promises";
import { createServer } from "node:http";
import { createServer as createTlsServer } from "node:https";
import { dirname, join } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { fileURLToPath, pathToFileURL } from "node:url";
import { promisify } from "node:util";

import { connectProxy } from "../codex_connect_proxy.mjs";

const run = promisify(execFile);
const [snapshot, args2, args3, args4, round] = process.argv.slice(2);
const manifest = (path) => readFile(path, "utf8").then(JSON.parse);
const provider = "google-vertex";
const payloadText = "vertex credentials fixture";
const content = { candidates: [{ content: { role: "model", parts: [{ text: "vertex ok" }] } }],
  responseId: "vertex-fixture-response" };
const finish = { candidates: [{ finishReason: "STOP" }],
  usageMetadata: { promptTokenCount: 12, candidatesTokenCount: 3, totalTokenCount: 15 } };
const sse = (event) => "data: " + JSON.stringify(event) + "\n\n";

async function control(origin, side, id, action) {
  const response = await fetch(origin + "/control/" + side + "/" + id + "/" + action);
  assert.equal(response.status, 204, action);
}

async function observePi(snapshot, casesFile, origin) {
  const plan = await manifest(casesFile);
  const packageJson = pathToFileURL(join(dirname(snapshot), "package.json")).href;
  const load = (entry = "") => import(import.meta.resolve("@earendil-works/pi-ai" + entry, packageJson));
  const { createModels } = await load();
  const { googleVertexProvider } = await load("/providers/google-vertex");
  const { cleanupSessionResources } = await load("/session-resources");
  assert.equal(new URL(process.env.HTTPS_PROXY).hostname, "127.0.0.1");
  const output = {};
  for (const step of plan.cases) {
    const { id } = step;
    const registration = step.registration;
    const project = registration?.project ?? registration?.legacyProject;
    const location = registration?.location ?? registration?.legacyLocation;
    const docs = { ...step.host, HOME: step.home, USERPROFILE: step.home, APPDATA: step.appdata,
      GCE_METADATA_HOST: new URL(origin).host };
    const saved = { ...process.env };
    Object.assign(process.env, docs);
    let reads = 0;
    const credentials = { async read() {
      reads++;
      if (step.stored.oauth) return { type: "oauth", access: "fixture-oauth", refresh: "fixture-refresh",
        expires: Date.now() + 3_600_000 };
      const { key } = step.stored;
      // Pi's builtin checks readiness using the credential/environment scope.
      const env = step.piStoredScope
        ? { GOOGLE_CLOUD_PROJECT: project, GOOGLE_CLOUD_LOCATION: location }
        : step.stored.env;
      return key !== undefined || env ? { type: "api_key", key, env } : undefined;
    } };
    const models = createModels({ credentials });
    models.setProvider(googleVertexProvider());
    const listed = models.getModel(provider, plan.model);
    assert.ok(listed);
    const model = { ...listed, id: step.model ?? listed.id, baseUrl: step.base ?? listed.baseUrl };
    const mark = action => control(origin, "pi", id, action);
    await mark("begin");
    const ready = Boolean(await models.checkAuth(provider));
    await mark("checked");
    let lookup = null;
    if (step.lookup) {
      const resolved = await models.getAuth(model);
      lookup = { ready: Boolean(resolved), token: resolved?.auth.apiKey ?? null,
        base: resolved?.auth.baseUrl ?? null };
      await mark("lookup");
    }
    const controller = new AbortController();
    const context = { messages: [{ role: "user", content: payloadText, timestamp: 0 }] };

    async function dispatch(mode, controller) {
      const events = [];
      const opts = { apiKey: step.key, env: step.env, maxTokens: plan.maxTokens, maxRetries: 0,
        signal: controller.signal, sessionId: id, headers: { "x-fixture-case": id },
        fetch(input, init) {
          const url = new URL(input instanceof Request ? input.url : input);
          assert.ok(plan.hosts.includes(url.hostname) && url.protocol === "https:" &&
            !url.username && !url.password && url.pathname.endsWith(":streamGenerateContent"));
          return fetch(input, { ...init, redirect: "error" });
        },
        async onPayload() {
          await mark("payload");
          if (mode === "payload-reject") throw new Error("fixture payload rejected");
          if (mode === "payload") {
            await mark("cancel");
            controller.abort();
          }
        },
        onProviderStreamEvent: event => mark(event.candidates?.[0]?.finishReason ? "raw-finish" : "raw-content"),
        onResponse: ({ status }) => mark("http-" + status),
      };
      if (mode === "before") {
        await mark("cancel");
        controller.abort();
      }
      const eventsStream = registration
        ? models.stream(model, context, { ...opts, project, location, thinking: { enabled: false } })
        : models.streamSimple(model, context, opts);
      const exchange = mode === "exchange" ? (async () => {
        await mark("wait-held");
        controller.abort();
        await mark("cancel");
        await mark("release");
      })() : null;
      for await (const event of eventsStream) {
        events.push(event.type);
        if (mode === "model" && event.type === "text_delta") {
          await mark("cancel");
          controller.abort();
        }
      }
      const result = await eventsStream.result();
      await Promise.all([exchange, mark("terminal")]);
      if (mode === "model" || mode === "exchange") await mark("settled");
      return { events, stop: result.stopReason, rawStop: result.rawStopReason ?? null,
        text: result.content.filter(part => part.type === "text").map(part => part.text).join(""),
        usage: [result.usage.input, result.usage.output, result.usage.totalTokens],
        error: result.errorMessage ?? null };
    }

    const first = await dispatch(step.cancel, controller);
    let reopened = null;
    if (step.reopen) {
      cleanupSessionResources(id);
      await mark("cleanup");
      reopened = await dispatch(null, new AbortController());
    }
    output[id] = { ready, lookup, reads, first, reopened };
    await mark("end");
    for (const name of Object.keys(docs)) {
      if (saved[name] === undefined) delete process.env[name];
      else process.env[name] = saved[name];
    }
  }
  console.log("VERTEX_TRACE " + JSON.stringify(output));
}

async function materialize(plan, root, origin, privateKey) {
  const expanded = [];
  for (const step of plan.cases) {
    const dir = join(root, step.id);
    const home = join(dir, "home");
    const appdata = join(dir, "appdata");
    const sdk = join(dir, "cloud-config");
    const input = Object.fromEntries(["host-adc", "stored-adc", "call-adc", "bad-json", "absent",
      "user-adc", "service-adc"].map(name => ["@" + name, join(dir, name + ".json")]));
    input["@sdk-dir"] = sdk;
    const expand = env => Object.fromEntries(Object.entries(env ?? {}).map(([name, value]) => [
      name, value.startsWith("@") ? input[value] : value,
    ]));
    const file = (label) => ({
      type: "external_account",
      audience: "//iam.googleapis.com/projects/123456789/locations/global/workloadIdentityPools/fixture/providers/oidc",
      subject_token_type: "urn:ietf:params:oauth:token-type:jwt",
      token_url: origin + "/sts",
      credential_source: { url: origin + "/subject/" + label, format: { type: "text" } },
    });
    async function create(path, value) {
      await mkdir(dirname(path), { recursive: true });
      await writeFile(path, typeof value === "string" ? value : JSON.stringify(value), { flag: "wx" });
    }
    for (const label of ["host", "stored", "call"]) await create(input["@" + label + "-adc"], file(label));
    await create(input["@bad-json"], "{ bad fixture");
    if (step.isolated_ca) {
      await create(input["@user-adc"], { type: "authorized_user", client_id: "fixture-cid",
        client_secret: "fixture-csec", refresh_token: "fixture-refresh", quota_project_id: "fixture-quota" });
      await create(input["@service-adc"], { type: "service_account", project_id: "sa-file-project",
        client_email: "fixture@fixture-project.iam.gserviceaccount.com", private_key: privateKey,
        token_uri: "https://oauth2.googleapis.com/token" });
    }
    for (const layout of step.defaults ?? []) {
      const kind = layout === "native" ? (process.platform === "win32" ? "appdata" : "home") : layout;
      const prefix = { home: join(home, ".config", "gcloud"), appdata: join(appdata, "gcloud"), sdk }[kind];
      await create(join(prefix, "application_default_credentials.json"), file(kind));
    }
    await Promise.all([home, appdata].map(path => mkdir(path, { recursive: true })));
    expanded.push({ ...step, home, appdata, host: expand(step.host), env: expand(step.env),
      stored: { ...step.stored, ...(step.stored.env ? { env: expand(step.stored.env) } : {}) } });
  }
  return { ...plan, cases: expanded };
}

async function pair(snapshot, executable, file, output, round) {
  const plan = await manifest(file);
  const cases = new Map(plan.cases.map(spec => [spec.id, spec]));
  const key = await readFile(join(output, "fixture-key.pem"), "utf8");
  const publicKey = createPublicKey(key);
  const tls = { cert: await readFile(join(output, "fixture-cert.pem")), key };
  const traces = { pi: {}, rust: {} };
  const connectByCase = { pi: {}, rust: {} };
  const held = new Map();
  const peerErrors = [];
  let active;
  let connectStart = 0;
  function hold(response, kind, body, rotation) {
    const state = { kind, response, body, rotation, finished: false, closed: false };
    held.set(active.side + "/" + active.id, state);
    response.on("finish", () => { state.finished = true; });
    response.on("close", () => { state.closed = true; });
  }
  function jsonResponse(response, status, data) {
    response.writeHead(status, { "content-type": "application/json", connection: "close" }).end(JSON.stringify(data));
  }
  async function awaitUntil(condition, message) {
    for (let i = 0; i < 500 && !condition(); i++) await sleep(10);
    assert.ok(condition(), message);
  }
  async function receive(request, response) {
    if (request.url.startsWith("/control/")) {
      const [, , side, id, action] = request.url.split("/");
      assert.ok(side in traces && cases.has(id));
      const slot = side + "/" + id;
      if (action === "begin") {
        assert.equal(active, undefined);
        active = { side, id };
        traces[side][id] = [];
        connectStart = proxy.records.length;
      }
      assert.deepEqual(active, { side, id });
      const trace = traces[side][id];
      if (action === "wait-held") {
        await awaitUntil(() => held.has(slot), "no held request: " + slot);
      } else if (action === "release") {
        const item = held.get(slot);
        assert.ok(item && !item.finished && !item.closed);
        trace.push(["release", item.kind]);
        jsonResponse(item.response, 200, item.body);
      } else if (action === "settled") {
        const item = held.get(slot);
        assert.ok(item);
        await awaitUntil(() => item.closed, "held request still open: " + slot);
        trace.push(["settled", item.kind, item.finished, item.rotation]);
      } else {
        trace.push([action]);
        if (action === "end") {
          connectByCase[side][id] = proxy.records.slice(connectStart).map(row => row.authority);
          active = undefined;
        }
      }
      response.writeHead(204, { connection: "close" }).end();
      return;
    }
    assert.ok(active, "request outside a case " + request.url);
    const { side, id } = active;
    const step = cases.get(id);
    const trace = traces[side][id];
    const host = request.headers.host;
    const auth = request.headers.authorization ?? null;
    const apiKey = request.headers["x-goog-api-key"] ?? null;
    const quota = request.headers["x-goog-user-project"] ?? null;
    const row = { method: request.method, host, path: request.url, auth, apiKey, quota };
    const segments = [];
    for await (const bytes of request) segments.push(bytes);
    const body = Buffer.concat(segments).toString("utf8");
    const slot = side + "/" + id;
    if (request.url.startsWith("/subject/")) {
      assert.equal(request.method, "GET");
      const supplier = request.url.split("/").at(-1);
      assert.ok(["host", "stored", "call", "home", "appdata", "sdk"].includes(supplier));
      trace.push(["subject", { ...row, status: 200 }]);
      response.writeHead(200, { "content-type": "text/plain", connection: "close" }).end("subject-" + supplier);
      return;
    }
    if (request.url === "/sts" || (host === "oauth2.googleapis.com" && request.url === "/token")) {
      assert.equal(request.method, "POST");
      const kind = request.url === "/sts" ? "sts" : "oauth";
      const form = Object.fromEntries(new URLSearchParams(body));
      const supplier = form.subject_token?.replace("subject-", "") ??
        (form.grant_type === "refresh_token" ? "user" : "service");
      if (form.assertion) {
        const [header, payload, signature] = form.assertion.split(".");
        const read = value => JSON.parse(Buffer.from(value, "base64url").toString("utf8"));
        assert.ok(verify("RSA-SHA256", Buffer.from(header + "." + payload), publicKey, Buffer.from(signature, "base64url")));
        const { iat, exp, ...claims } = read(payload);
        assert.equal(exp - iat, 3600);
        assert.ok(Math.abs(Date.now() / 1000 - iat) < 120);
        row.assertion = { header: read(header), claims };
      }
      const token = { access_token: "bearer-" + supplier, token_type: "Bearer", expires_in: 3600 };
      const reply = step.token_error ? 400 : 200;
      trace.push([kind, { ...row, body, form, status: reply }]);
      if (step.cancel === "exchange" && !held.has(slot)) {
        const rotation = supplier === "user";
        hold(response, kind, rotation
          ? { ...token, refresh_token: "fixture-rotated", expires_in: step.renew ? 60 : 3600 }
          : token, rotation);
      } else if (reply === 400) {
        jsonResponse(response, reply, { error: "invalid_grant", error_description: "fixture STS rejected" });
      } else {
        if (held.get(slot)?.rotation) token.access_token += "-reopen";
        jsonResponse(response, reply, token);
      }
      return;
    }
    assert.ok(plan.hosts.includes(host) && request.url.includes(":streamGenerateContent?alt=sse"));
    assert.equal(request.method, "POST");
    assert.equal(request.headers["x-fixture-case"], id);
    const status = step.model_error ? 403 : 200;
    trace.push(["model", { ...row, body: JSON.parse(body), status }]);
    if (status !== 200) {
      jsonResponse(response, status, { error: { code: status, message: "fixture policy rejected", status: "PERMISSION_DENIED" } });
      return;
    }
    response.writeHead(200, { "content-type": "text/event-stream", connection: "close" });
    response.write(sse(content));
    if (step.cancel === "model" && !held.has(slot)) hold(response, "model", null, false);
    else response.end(sse(finish));
  }
  const sockets = new Set();
  const handler = (request, response) => receive(request, response).catch(error => {
    peerErrors.push(error.stack);
    response.destroy();
  });
  const http = createServer(handler);
  const https = createTlsServer(tls, handler);
  for (const server of [http, https]) {
    server.on("connection", socket => {
      sockets.add(socket);
      socket.on("close", () => sockets.delete(socket));
    });
    server.listen(0, "127.0.0.1");
    await once(server, "listening");
  }
  const origin = "http://127.0.0.1:" + http.address().port;
  const targets = new Map(plan.hosts.map(host => [host + ":443", {
    host: "127.0.0.1", port: https.address().port,
  }]));
  const proxy = await connectProxy(targets, ["authorization", "x-goog-api-key", "x-goog-user-project"]);
  try {
    const dir = join(output, "round-" + round + "-inputs");
    const input = join(dir, "expanded.json");
    await writeFile(input, JSON.stringify(await materialize(plan, dir, origin, key)), { flag: "wx" });
    const env = { ...process.env, NODE_USE_ENV_PROXY: "1", NODE_EXTRA_CA_CERTS: join(output, "fixture-ca.pem"),
      HTTPS_PROXY: proxy.url, HTTP_PROXY: proxy.url, NO_PROXY: "127.0.0.1" };
    const options = { env, timeout: 55_000, maxBuffer: 2_000_000 };
    const decode = ({ stdout, stderr }) => {
      if (stderr) console.error(stderr);
      return JSON.parse(stdout.split("\n").find(line => line.startsWith("VERTEX_TRACE ")).slice(13));
    };
    const pi = decode(await run(process.execPath, ["--experimental-import-meta-resolve",
      fileURLToPath(import.meta.url), snapshot, "pi", input, origin], options));
    const rust = decode(await run(executable, [input, origin, proxy.url, join(output, "fixture-ca.pem")], options));
    assert.deepEqual(peerErrors, []);
    await proxy.released();
    assert.ok(proxy.records.every(row => row.status === 200 && row.closed && !row.originCredentialsAtProxy));
    console.log(JSON.stringify({ platform: process.platform, pi, rust, wire: traces,
      connect: proxy.records, connectByCase }));
  } catch (error) {
    console.error(...peerErrors, error.stdout ?? "", error.stderr ?? "");
    throw error;
  } finally {
    await proxy.finish();
    for (const socket of sockets) socket.destroy();
    await Promise.all([http, https].map(server => new Promise(done => server.close(done))));
  }
}

if (args2 === "pi") await observePi(snapshot, args3, args4);
else await pair(snapshot, args2, args3, args4, round);
