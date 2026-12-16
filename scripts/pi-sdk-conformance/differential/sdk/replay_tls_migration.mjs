import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { once } from "node:events";
import { mkdir, readFile, writeFile } from "node:fs/promises";
import { createServer } from "node:https";
import { resolve } from "node:path";
import { setDefaultCACertificates } from "node:tls";
import { fileURLToPath, pathToFileURL } from "node:url";
import { parseEnv, promisify } from "node:util";
import { setTimeout as delay } from "node:timers/promises";

const run = promisify(execFile);
const script = fileURLToPath(import.meta.url);
const fixturePath = new URL("../../../../crates/opi-ai/tests/support/tls_fixtures.rs", import.meta.url);
const route = "zai-coding-cn";
const model = "glm-5.3-flash";
const path = "/api/coding/paas/v4";
const pathForChat = path + "/chat/completions";
const liveBase = "https://open.bigmodel.cn" + path;
const prompt = "Reply with only the word OK.";
const session = "opi-tls-migration";
const syntheticKey = "fixture-tls-migration-key";
const trials = 3;

const cases = [
  { name: "default-private", trust: "default", pi: "rejected", rust: "rejected" },
  { name: "default-with-ssl-file", trust: "default", native: "ca", pi: "rejected", rust: "rejected" },
  { name: "system-existing-store", trust: "system", pi: "rejected", rust: "rejected" },
  { name: "system-configured-file", trust: "system", native: "ca", pi: "ok", rust: "ok" },
  { name: "system-empty-file", trust: "system", native: "empty", pi: "rejected", rust: "setup" },
  { name: "node-environment-only", trust: "default", nodeExtra: "ca", pi: "ok", rust: "rejected" },
  { name: "extra-pem", trust: "extra", ca: "ca", pi: "ok", rust: "ok" },
  { name: "replacement-pem", trust: "explicit", ca: "ca", pi: "ok", rust: "ok" },
  { name: "replacement-wrong-ca", trust: "explicit", ca: "other", pi: "rejected", rust: "rejected" },
  { name: "replacement-wrong-name", trust: "explicit", ca: "ca", peer: "wronghost", pi: "rejected", rust: "rejected" },
  { name: "replacement-expired-leaf", trust: "explicit", ca: "ca", peer: "expired", pi: "rejected", rust: "rejected" },
];

function childEnv(extra = {}) {
  return Object.assign(Object.fromEntries(
    ["PATH", "SystemRoot", "WINDIR", "TEMP", "TMP", "TMPDIR"]
      .filter((key) => process.env[key] !== undefined)
      .map((key) => [key, process.env[key]]),
  ), extra);
}

function childArgs(runtime, install, observer, base, trust, ca, key) {
  const env = childEnv({ ZAI_CODING_CN_API_KEY: key });
  if (runtime === "pi") {
    const flags = trust === "system" ? ["--use-system-ca"] : [];
    if (trust === "extra") env.NODE_EXTRA_CA_CERTS = ca;
    return {
      exe: process.execPath,
      args: [...flags, script, "pi", install, base, trust === "explicit" ? ca : "default"],
      env,
    };
  }
  env.OPI_TLS_MIGRATION_BASE = base;
  env.OPI_TLS_MIGRATION_PROFILE = trust;
  if (ca) env.OPI_TLS_MIGRATION_CA = ca;
  return {
    exe: observer, args: ["--ignored", "--exact", "migration_observer::public_sdk_trust", "--nocapture"], env,
  };
}

async function childReport({ exe, args, env }) {
  let stdout;
  try {
    ({ stdout } = await run(exe, args, { env, timeout: 38_000, windowsHide: true }));
  } catch (error) {
    throw new Error("Observer process failed with code " + error.code);
  }
  const reports = stdout.split(/\r?\n/).filter((line) => line.startsWith("TLS_MIGRATION "));
  assert.equal(reports.length, 1, "observer must deliver one report");
  return JSON.parse(reports[0].slice("TLS_MIGRATION ".length));
}

async function observePi(install, base, replacement) {
  if (replacement !== "default") setDefaultCACertificates([await readFile(replacement, "utf8")]);
  const packageDir = resolve(install, "node_modules/@earendil-works/pi-ai");
  const manifest = JSON.parse(await readFile(resolve(packageDir, "package.json"), "utf8"));
  assert.equal(manifest.version, "1.6.1");
  const dist = (file) => import(pathToFileURL(resolve(packageDir, "dist", file)));
  const { createModels, cleanupSessionResources } = await dist("index.js");
  const { zaiCodingCnProvider } = await dist("providers/zai-coding-cn.js");
  const models = createModels();
  models.setProvider(zaiCodingCnProvider());
  const managed = models.getModel(route, model);
  assert.equal(managed.baseUrl, liveBase);
  const selected = base === liveBase ? managed : { ...managed, baseUrl: base };
  const trace = [];
  let sends = 0;
  const fetch = globalThis.fetch;
  globalThis.fetch = (input, init) => {
    assert.equal(input instanceof Request ? input.url : String(input), base + "/chat/completions");
    assert.equal(++sends, 1, "one fetch per call");
    return fetch(input, { ...init, redirect: "error" });
  };
  const call = models.streamSimple(
    selected, { messages: [{ role: "user", content: prompt, timestamp: 0 }] },
    {
      sessionId: session, cacheRetention: "none", maxTokens: 96, maxRetries: 0,
      signal: AbortSignal.timeout(22_000),
      onPayload(body) {
        trace.push({ event: "payload", model: body.model, stream: body.stream, max_tokens: body.max_tokens });
      },
      onResponse(head) {
        trace.push({ event: "response", status: head.status });
      },
    },
  );
  for await (const event of call) trace.push({ event: event.type });
  const result = await call.result();
  const text = result.content.filter((item) => item.type === "text").map((item) => item.text).join("");
  await cleanupSessionResources(session);
  return {
    trace, sends, stop: result.stopReason, expected_text: text.trim() === "OK",
    cleanup: true, response_id: base !== liveBase ? result.responseId ?? null : null,
  };
}

function fixture(source, name) {
  const block = source.match(new RegExp("pub const " + name + ': &str = concat!\\(\\s*([\\s\\S]*?)\\n\\);'))?.[1];
  assert.ok(block, "missing TLS fixture " + name);
  return [...block.matchAll(/"(?:[^"\\]|\\.)*"/g)].map(([line]) => JSON.parse(line)).join("");
}

async function startPeer(source, kind) {
  const identity = { rsa: "RSA", wronghost: "WRONGHOST", expired: "EXPIRED" }[kind];
  const trace = { dials: 0, closed: 0, secure: 0, failures: 0, requests: [] };
  const sockets = new Set();
  const cert = fixture(source, "CERT_SERVER_" + identity);
  const key = fixture(source, "KEY_SERVER_" + identity);
  const peer = createServer({ cert, key }, async (req, res) => {
    let body = "";
    for await (const chunk of req) body += chunk;
    trace.requests.push({
      method: req.method, url: req.url,
      auth: req.headers.authorization === "Bearer " + syntheticKey,
      http: req.httpVersion, tls: req.socket.getProtocol(), body: JSON.parse(body),
    });
    const frame = (delta, finish_reason, usage) => JSON.stringify({
      id: "tls-migration", object: "chat.completion.chunk", model,
      choices: [{ index: 0, delta, finish_reason }], ...(usage ? { usage } : {}),
    });
    res.writeHead(200, { "content-type": "text/event-stream", connection: "close" });
    res.end(
      "data: " + frame({ role: "assistant", content: "OK" }, null)
      + "\n\ndata: " + frame({}, "stop", { prompt_tokens: 3, completion_tokens: 1, total_tokens: 4 })
      + "\n\ndata: [DONE]\n\n",
    );
  });
  peer.on("connection", (socket) => {
    trace.dials++;
    sockets.add(socket);
    socket.once("close", () => { sockets.delete(socket); trace.closed++; });
  });
  peer.on("secureConnection", () => trace.secure++);
  peer.on("tlsClientError", () => trace.failures++);
  peer.listen(0, "127.0.0.1");
  await once(peer, "listening");
  return {
    base: "https://127.0.0.1:" + peer.address().port + path,
    async close() {
      try {
        for (let turn = 0; sockets.size && turn < 100; turn++) await delay(10);
        assert.equal(sockets.size, 0, "all observed sockets released before peer shutdown");
      } finally {
        for (const socket of sockets) socket.destroy();
        await new Promise((resolveClose) => peer.close(resolveClose));
      }
      return trace;
    },
  };
}

function expectedEvents(report, accepted) {
  const events = report.trace.map(({ event }) => event);
  if (!accepted) return ["payload", "error"];
  const deltaCount = events.filter((event) => event === "text_delta").length;
  assert.ok(deltaCount > 0, "model must deliver at least one text delta");
  return ["payload", "response", "start", "text_start", ...Array(deltaCount).fill("text_delta"), "text_end", "done"];
}

export function checkReport(report, outcome, runtime, local) {
  if (outcome === "setup") {
    assert.deepEqual(report, { trace: [], setup: "HostRootsUnavailable" });
    return;
  }
  const accepted = outcome === "ok";
  assert.deepEqual(report.trace.map(({ event }) => event), expectedEvents(report, accepted));
  assert.deepEqual(report.trace[0], { event: "payload", model, stream: true, max_tokens: 96 });
  assert.equal(report.stop, accepted ? "stop" : "error");
  assert.equal(report.expected_text, accepted);
  assert.equal(report.cleanup, true);
  if (runtime === "pi") assert.equal(report.sends, 1);
  if (runtime === "rust") assert.equal(report.failure, accepted ? null : "Network");
  if (!accepted) return;
  assert.equal(report.trace[1].status, 200);
  if (local) {
    assert.equal(report.response_id, "tls-migration");
    assert.equal(report.trace.filter(({ event }) => event === "text_delta").length, 1);
  }
}

function messages(body) {
  return body.messages.map(({ role, content }) => [
    role,
    typeof content === "string" ? content : content.map(({ text }) => text).join(""),
  ]);
}

export function checkPeer(peer, outcome) {
  if (outcome === "setup") {
    assert.deepEqual(peer, { dials: 0, closed: 0, secure: 0, failures: 0, requests: [] });
    return;
  }
  assert.equal(peer.dials, 1);
  assert.equal(peer.closed, 1);
  if (outcome !== "ok") {
    assert.equal(peer.requests.length, 0);
    assert.equal(peer.failures, 1);
    return;
  }
  assert.equal(peer.secure, 1);
  assert.equal(peer.failures, 0);
  assert.equal(peer.requests.length, 1);
  const request = peer.requests[0];
  assert.equal(request.method, "POST");
  assert.equal(request.url, pathForChat);
  assert.equal(request.auth, true);
  assert.equal(request.http, "1.1");
  assert.equal(request.tls, "TLSv1.3");
  assert.equal(request.body.model, model);
  assert.equal(request.body.stream, true);
  assert.equal(request.body.max_tokens, 96);
  assert.deepEqual(request.body.stream_options, { include_usage: true });
  assert.deepEqual(request.body.thinking, { type: "disabled" });
  assert.deepEqual(messages(request.body), [["user", prompt]]);
  assert.equal(request.body.tools, undefined);
}

function checkLocal({ platform, rows }) {
  const expected = Array.from({ length: trials }, () => cases.map(({ name }) => name)).flat();
  assert.deepEqual(rows.map(({ name }) => name), expected);
  for (let i = 0; i < rows.length; i++) {
    const { trial, name, pi, rust } = rows[i];
    assert.equal(trial, Math.floor(i / cases.length) + 1);
    const scenario = cases[i % cases.length];
    const usesPlatformStore = platform === "win32" || platform === "darwin";
    const piOutcome = name === "system-configured-file" && usesPlatformStore ? "rejected" : scenario.pi;
    for (const [runtime, run, outcome] of [["pi", pi, piOutcome], ["rust", rust, scenario.rust]]) {
      try {
        checkReport(run.report, outcome, runtime, true);
        checkPeer(run.peer, outcome);
      } catch (error) {
        throw new Error(name + " (" + runtime + "): " + error.message, { cause: error });
      }
    }
    if (piOutcome === "ok" && scenario.rust === "ok") {
      assert.deepEqual(pi.peer.requests[0].body, rust.peer.requests[0].body, name);
    }
  }
}

async function local(install, observer, output) {
  const source = await readFile(fixturePath, "utf8");
  await mkdir(output);
  const certs = {};
  for (const [type, pem] of [["ca", fixture(source, "CERT_CA")], ["other", fixture(source, "CERT_OTHER_CA")], ["empty", ""]]) {
    certs[type] = resolve(output, type + ".pem");
    await writeFile(certs[type], pem);
  }
  const emptyDir = resolve(output, "empty-dir");
  await mkdir(emptyDir);
  const rows = [];
  for (let trial = 1; trial <= trials; trial++) {
    for (const scenario of cases) {
      const row = { trial, name: scenario.name };
      for (const runtime of ["pi", "rust"]) {
        const peer = await startPeer(source, scenario.peer ?? "rsa");
        const command = childArgs(runtime, install, observer, peer.base, scenario.trust, certs[scenario.ca], syntheticKey);
        if (scenario.native) {
          command.env.SSL_CERT_FILE = certs[scenario.native];
          command.env.SSL_CERT_DIR = emptyDir;
        }
        if (scenario.nodeExtra) command.env.NODE_EXTRA_CA_CERTS = certs[scenario.nodeExtra];
        try {
          row[runtime] = { report: await childReport(command) };
        } finally {
          const trace = await peer.close();
          if (row[runtime]) row[runtime].peer = trace;
        }
      }
      rows.push(row);
    }
  }
  const result = { platform: process.platform, node: process.version, rows };
  await writeFile(resolve(output, "local.json"), JSON.stringify(result, null, 2) + "\n");
  checkLocal(result);
  console.log(rows.length + " local TLS pairs passed");
}

async function live(install, observer, envFile, output) {
  const key = parseEnv(await readFile(envFile, "utf8")).ZHIPU_API_KEY;
  assert.ok(key, "ZHIPU_API_KEY unavailable");
  const result = { platform: process.platform, node: process.version, endpoint: liveBase + "/chat/completions", model };
  for (const runtime of ["pi", "rust"]) {
    result[runtime] = await childReport(childArgs(runtime, install, observer, liveBase, "default", null, key));
  }
  await writeFile(output, JSON.stringify(result, null, 2) + "\n", { flag: "wx" });
  for (const runtime of ["pi", "rust"]) checkReport(result[runtime], "ok", runtime, false);
  console.log("Live default model pair passed");
}

if (import.meta.main) {
  const [mode, ...args] = process.argv.slice(2);
  if (mode === "pi" && args.length === 3 && process.env.ZAI_CODING_CN_API_KEY) {
    console.log("TLS_MIGRATION " + JSON.stringify(await observePi(...args)));
  } else if (mode === "local" && args.length === 3) {
    await local(...args.map((arg) => resolve(arg)));
  } else if (mode === "verify" && args.length === 1) {
    checkLocal(JSON.parse(await readFile(args[0], "utf8")));
    console.log("Local TLS evidence passed regrading");
  } else if (mode === "live" && args.length === 4) {
    await live(...args.map((arg) => resolve(arg)));
  } else {
    throw new Error("Usage: local <pi-install> <rust-observer> <new-dir> | verify <local.json> | live <pi-install> <rust-observer> <env-file> <new-json>");
  }
}
