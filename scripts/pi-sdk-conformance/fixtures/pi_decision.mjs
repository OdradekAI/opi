// Replay the frozen Pi package and the Rust classifier_contract binary against one HTTP peer.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { readFileSync } from "node:fs";
import { createServer } from "node:http";
import { resolve } from "node:path";
import { createInterface } from "node:readline";
import { json } from "node:stream/consumers";
import { pathToFileURL } from "node:url";

const [install, rustBinary] = process.argv.slice(2);
assert.ok(install, "pass the verified Pi 1.6.1 consumer directory");
const parent = pathToFileURL(resolve(install, "package.json")).href;
const version = JSON.parse(readFileSync(resolve(install, "node_modules/@earendil-works/pi-ai/package.json"))).version;
assert.equal(version, "1.6.1");
const { classify } = await import(import.meta.resolve("@earendil-works/pi-ai/api/pi-decision", parent));
const fixture = JSON.parse(readFileSync(new URL("../../../crates/opi-ai/tests/data/pi-decision.json", import.meta.url)));

const success = { status: 200, body: fixture.reply };
const invalid = structuredClone(fixture.reply);
invalid.answers.urgency.score = 4;
const scenarios = [
  { id: "success", steps: [success], terminal: "stop", metadata: true },
  { id: "invalid_answer", steps: [{ status: 200, body: invalid }], terminal: "error", metadata: true, kind: "stream" },
  { id: "incomplete_success_body", steps: [{ status: 200, cut: true }], terminal: "error", kind: "network" },
  { id: "incomplete_error_body", steps: [{ status: 503, cut: true }], terminal: "error", kind: "network" },
  { id: "retry_after_503", steps: [{ status: 503, body: { error: { message: "fixture retry" } } }, success], terminal: "stop", metadata: true },
  { id: "forbidden", steps: [{ status: 403, body: { error: { message: "fixture private error" } } }], terminal: "error", kind: "auth" },
  { id: "cancel_held_body", steps: [{ status: 200, held: true }], terminal: "aborted", kind: "cancelled" },
];

let active;
const server = createServer(async (request, response) => {
  const run = active;
  try {
    assert.equal(request.method, "POST");
    assert.equal(request.url, "/gateway/v1/decision");
    assert.equal(request.headers.authorization, "Bearer fixture-key");
    assert.equal(request.headers["x-fixture-option"], "request");
    assert.match(request.headers["content-type"], /^application\/json\b/);
    assert.equal(run.release, undefined);
    const attempt = run.attempts.length + 1;
    const step = run.scenario.steps[attempt - 1];
    assert.ok(step, "unexpected retry");
    const body = await json(request);
    const expectedContext = structuredClone(fixture.context);
    expectedContext.state.fixture = "observer";
    assert.deepEqual(body, { model: "fixture-model", context: expectedContext, options: { sessionId: fixture.sessionId } });
    assert.deepEqual(Object.keys(body.context.questions), Object.keys(fixture.context.questions));
    run.attempts.push({
      path: request.url, authorization: request.headers.authorization,
      override: request.headers["x-fixture-option"], body,
    });
    run.trail.push(["request", attempt]);
    const bytes = step.body === undefined ? Buffer.from("{") : Buffer.from(JSON.stringify(step.body));
    response.writeHead(step.status, {
      "content-type": "application/json", "content-length": step.cut || step.held ? 100 : bytes.length,
      "x-fixture-attempt": String(attempt), "retry-after": "0", connection: "close",
    });
    run.trail.push(["response-head", attempt, step.status]);
    response.on("close", () => {
      if (step.held) run.disconnect(!response.writableEnded);
    });
    run.release = (status, marker) => {
      assert.equal(status, step.status);
      assert.equal(marker, String(attempt));
      run.trail.push(["onResponse", attempt, status]);
      run.release = undefined;
      if (step.held) return;
      if (step.cut) {
        run.trail.push(["cut-body", attempt]);
        response.write(bytes, () => response.destroy());
      } else {
        run.trail.push(["send-body", attempt]);
        response.end(bytes);
      }
    };
    response.flushHeaders();
  } catch (error) {
    run.peerError = error;
    response.destroy();
  }
});

function headersArrived(status, marker) {
  assert.equal(typeof active.release, "function", "callback must see the outstanding response headers");
  active.release(status, marker);
}

async function runPi(base, scenario) {
  const cancel = new AbortController();
  const result = await classify({
    type: "classifier", id: "fixture-model", name: "Fixture model", api: "pi-decision",
    provider: "decision-gateway", baseUrl: base, input: ["text", "image"],
    contextWindow: 1000, cost: { input: 1, output: 0, cacheRead: 0, cacheWrite: 0 },
    headers: { "x-fixture-option": "model" },
  }, structuredClone(fixture.context), {
    apiKey: "fixture-key", sessionId: fixture.sessionId, maxRetries: 2, timeoutMs: 4000,
    headers: { "X-Fixture-Option": "request" }, signal: cancel.signal,
    onPayload(body) {
      active.trail.push(["onPayload"]);
      const changed = structuredClone(body);
      changed.context.state.fixture = "observer";
      return changed;
    },
    onResponse({ status, headers }) {
      headersArrived(status, headers["x-fixture-attempt"]);
      if (scenario.terminal === "aborted") cancel.abort();
    },
  });
  const { timestamp, ...output } = result;
  assert.equal(typeof timestamp, "number");
  return output;
}

async function runRust(base, scenario) {
  const env = { ...process.env, OPI_PI_DECISION_PROBE_BASE: base };
  delete env.OPI_PI_DECISION_PROBE_ABORT;
  if (scenario.terminal === "aborted") env.OPI_PI_DECISION_PROBE_ABORT = "1";
  const child = spawn(resolve(rustBinary), ["pi_decision::paired_driver", "--exact", "--ignored", "--nocapture"],
    { env, stdio: ["ignore", "pipe", "pipe"], timeout: 8000 });
  const closed = once(child, "close");
  const stderr = [];
  child.stderr.on("data", chunk => stderr.push(chunk));
  const transcript = [];
  let result;
  for await (const line of createInterface({ input: child.stdout })) {
    transcript.push(line);
    if (line === "PAYLOAD") active.trail.push(["onPayload"]);
    if (line.startsWith("HEAD ")) {
      const [, status, marker] = line.split(" ");
      headersArrived(Number(status), marker);
    }
    if (line.startsWith("RESULT ")) {
      assert.equal(result, undefined);
      result = JSON.parse(line.slice(7));
    }
  }
  const [exit] = await closed;
  assert.equal(exit, 0, [...transcript, Buffer.concat(stderr).toString()].join("\n"));
  assert.ok(transcript.some(line => line.includes("1 passed; 0 failed; 0 ignored")));
  assert.ok(result, "the named Rust test must deliver a result");
  return result;
}

async function execute(base, scenario, runtime) {
  const disconnected = Promise.withResolvers();
  let timer;
  active = { scenario, attempts: [], trail: [], disconnect: disconnected.resolve };
  try {
    const result = await runtime(base, scenario);
    if (active.peerError) throw active.peerError;
    const peerDisconnected = scenario.terminal === "aborted" && await Promise.race([
      disconnected.promise,
      new Promise((_, reject) => { timer = setTimeout(() => reject(new Error("held peer did not disconnect")), 2000); }),
    ]);
    assert.equal(active.release, undefined);
    const expectedTrail = [["onPayload"]];
    for (const [index, step] of scenario.steps.entries()) {
      const n = index + 1;
      expectedTrail.push(["request", n], ["response-head", n, step.status], ["onResponse", n, step.status]);
      if (!step.held) expectedTrail.push([step.cut ? "cut-body" : "send-body", n]);
    }
    assert.deepEqual(active.trail, expectedTrail, scenario.id);
    assert.equal(active.attempts.length, scenario.steps.length);
    assert.equal(result.stopReason, scenario.terminal);
    assert.deepEqual(result.answers, scenario.terminal === "stop" ? fixture.reply.answers : {});
    assert.deepEqual(result.responseId ?? null, scenario.metadata ? fixture.reply.responseId : null);
    assert.deepEqual(result.usage ?? null, scenario.metadata ? fixture.reply.usage : null);
    if (scenario.terminal === "aborted") assert.equal(peerDisconnected, true);
    return { attempts: active.attempts, trail: active.trail, peerDisconnected, result };
  } finally {
    clearTimeout(timer);
  }
}

function compare(pi, rust) {
  const stableResult = ({ api, provider, model, stopReason, answers, responseId, usage }) =>
    ({ api, provider, model, stopReason, answers, responseId: responseId ?? null, usage: usage ?? null });
  assert.deepEqual(stableResult(rust.result), stableResult(pi.result));
  assert.deepEqual(rust.attempts, pi.attempts);
  assert.deepEqual(rust.trail, pi.trail);
  assert.equal(rust.peerDisconnected, pi.peerDisconnected);
}

server.listen(0, "127.0.0.1");
await once(server, "listening");
const base = "http://127.0.0.1:" + server.address().port + "/gateway/v1///";
try {
  const rows = [];
  for (const scenario of scenarios) {
    const pi = await execute(base, scenario, runPi);
    const rust = rustBinary ? await execute(base, scenario, runRust) : null;
    if (rust) {
      compare(pi, rust);
      assert.equal(rust.result.errorKind, scenario.kind ?? null, scenario.id);
      if (scenario.id === "forbidden") {
        assert.match(pi.result.errorMessage, /fixture private error/);
        assert.match(rust.result.errorMessage, /HTTP 403/);
        assert.doesNotMatch(rust.result.errorMessage, /fixture private error/);
      }
    }
    rows.push({ scenario: scenario.id, pi, rust });
  }
  if (rustBinary) {
    const wrong = structuredClone(rows[1].rust);
    delete wrong.result.responseId;
    assert.throws(() => compare(rows[1].pi, wrong), { code: "ERR_ASSERTION" });
  }
  console.log(JSON.stringify({ version, node: process.version, rows }));
} finally {
  server.closeAllConnections();
  await new Promise(done => server.close(done));
}
