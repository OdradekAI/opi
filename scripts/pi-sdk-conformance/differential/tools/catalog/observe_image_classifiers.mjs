// Drive both SDKs against the same local peer and record their public traces.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { readFileSync } from "node:fs";
import { createServer } from "node:http";
import { resolve } from "node:path";
import { text } from "node:stream/consumers";
import { pathToFileURL } from "node:url";

const [install, binary] = process.argv.slice(2);
const parent = pathToFileURL(resolve(install, "package.json")).href;
const load = (entry) => import(import.meta.resolve(`@earendil-works/pi-ai/${entry}`, parent));
const { createModels, createProvider } = await load("models");
const image = "openrouter-images";
const system = "typesafe-system-one";
const workers = "cloudflare-workers-ai-system-one";
const decisions = "openai-decisions";
const gateway = "pi-decision";
const llama = "llama-cpp-classify";
const lazyFactories = {
  [image]: "openrouterImagesApi",
  [system]: "typesafeSystemOneApi",
  [workers]: "cloudflareWorkersAISystemOneApi",
  [decisions]: "openAIDecisionsApi",
  [gateway]: "piDecisionApi",
  [llama]: "llamaCppClassifyApi",
};
const catalog = {
  [image]: ["openrouter", "google/gemini-2.5-flash-image", "/api/v1", "/chat/completions"],
  [system]: ["typesafe", "jev-fixture", "/v1", "/systemone"],
  [workers]: ["cloudflare-workers-ai", "@cf/cloudflare/clef", "/accounts/fixture/ai", "/run"],
  [decisions]: ["openai", "decision-fixture", "/v1", "/decisions"],
  [gateway]: ["radius", "fixture-model", "/gateway/v1", "/decision"],
  [llama]: ["llama-cpp", "local-fixture", "/v1", "/completion"],
};
const png = { type: "image", mimeType: "image/png", data: "QUJD" };
const webp = { type: "image", mimeType: "image/webp", data: "REVG" };
const questions = {
  quality: { type: "choice", instructions: "Decide quality.", criteria: { zed: "Better", alpha: "Worse" } },
  effort: { type: "score", instructions: "Rank effort.", criteria: ["low", "mid", "high"] },
  ready: { type: "bool", instructions: "Ready?", criteria: { true: "Yes.", false: "No." } },
};
const classifierContext = { state: { note: "Fixture state", available: true }, questions };
const imageContext = { input: [{ type: "text", text: "Keep the image order." }, png] };
const imageReply = {
  id: "gen-image-fixture",
  choices: [
    { message: { role: "assistant", content: "First choice", images: [
      { image_url: "data:image/png;base64,QUJD" },
      { image_url: { url: "data:image/webp;base64,REVG" } },
      { image_url: "https://example.invalid/ignored.png" },
      { image_url: "data:image/png;parameter=x;base64,SUc=" },
      { image_url: "data:image/png;base64,SU\nM=" },
      { image_url: "data:image/png;base64,SUc=\u2028" },
      { image_url: "data:image/png;base64," },
    ] }, finish_reason: "stop" },
    { message: { role: "assistant", content: "Ignored choice" }, finish_reason: "stop" },
  ],
  usage: { prompt_tokens: 2000, completion_tokens: 40,
    prompt_tokens_details: { cached_tokens: 1600, cache_write_tokens: 100 } },
};
const imageOnlyReply = { ...imageReply,
  choices: [{ message: { role: "assistant", content: null, images: [{ image_url: "data:image/png;base64,QUJD" }] } }],
};
const classificationUsage = { input_tokens: 2000, output_tokens: 40,
  input_tokens_details: { cached_tokens: 1600, cache_write_tokens: 100 } };
const classifierAnswers = {
  ready: { type: "noul", noul: 0.75 },
  quality: { type: "choice", choice: "zed", probabilities: { alpha: 0.2, zed: 0.8 }, confidence: 0.6 },
  effort: { type: "score", score: 0.5, confidence: 0.7 },
  extra: { type: "noul", noul: 0.2 },
};
const systemReply = { id: "gen-system-fixture", answers: classifierAnswers, usage: classificationUsage };
const decisionsReply = { id: "decision-wire-id", usage: classificationUsage, answers: [
  { type: "predicate", name: "ready", probability: 0.75 },
  { type: "choice", name: "quality", choice: "zed", confidence: 0.6,
    probabilities: [{ value: "alpha", probability: 0.2 }, { value: "zed", probability: 0.8 }] },
  { type: "score", name: "effort", score: 0.5, confidence: 0.7 },
] };
const decisionFixture = JSON.parse(readFileSync(
  new URL("../../../../../crates/opi-ai/tests/data/pi-decision.json", import.meta.url),
));
const ok = (body, control = "send") => ({ status: 200, body, control });
const http = (status, headers = {}, control = "send") => ({
  status, control, headers, body: { error: { message: "upstream-private-fixture" } },
});
const cut = { status: 200, raw: "{", control: "send" };
const hold = { status: 200, raw: "{", control: "hold" };
const withImages = { ...classifierContext, images: [png, { ...png, mimeType: "image/jpeg" }] };
const imageResponse = ok(imageReply);
const systemResponse = ok(systemReply, "after-observer");
const completion = (entries) => ({ completion_probabilities: [{
  top_logprobs: entries.map(([id, logprob]) => ({ id, logprob, token: String.fromCharCode(id), bytes: [] })),
}] });
const allLabels = [[65, -1.1], [66, -0.2], [48, -1.6], [49, -1.1], [50, -0.5], [300, -0.2], [301, -1.3]];
const llamaResponse = ok(completion(allLabels), "after-observer");

const cases = [
  ["image-models", image, [imageResponse], { entry: "models" }],
  ["image-direct", image, [ok(imageOnlyReply)], { imageOnly: true }],
  ["image-lazy", image, [imageResponse], { entry: "lazy" }],
  ["image-compat", image, [imageResponse], { entry: "compat" }],
  ["image-retry", image, [http(429, { "retry-after-ms": "1" }), imageResponse], { maxRetries: 1 }],
  ["image-error", image, [http(400)], { maxRetries: 2, terminal: "error" }],
  ["image-retry-cap", image, [http(429, { "retry-after-ms": "1000" })],
    { maxRetries: 2, maxRetryDelayMs: 100, terminal: "error" }],
  ["image-reject-on-error", image, [http(429, { "retry-after-ms": "1" }), imageResponse],
    { action: "reject-on-head", maxRetries: 1, terminal: "error", attempts: 1 }],
  ["image-reject-on-success", image, [imageResponse], { action: "reject-on-head", terminal: "error" }],
  ["image-timeout-retry", image, [hold, imageResponse],
    { maxRetries: 1, timeoutMs: 150, minimumRetryMs: 450 }],
  ["image-malformed-json", image, [cut], { maxRetries: 1, terminal: "error" }],
  ["image-missing-choices", image, [ok({ id: imageReply.id, usage: imageReply.usage })], { terminal: "error" }],
  ["image-partial-usage", image, [ok({ ...imageOnlyReply, usage: { completion_tokens: 2 } })], { imageOnly: true }],
  ["image-cancel-body", image, [hold], { action: "abort-in-flight", terminal: "aborted" }],
  ["typesafe-assets", system, [systemResponse], { entry: "models", context: withImages }],
  ["typesafe-retry", system, [http(503, { "retry-after": "0" }, "after-observer"), systemResponse],
    { maxRetries: 2 }],
  ["typesafe-malformed-json", system, [{ ...cut, control: "after-observer" }],
    { maxRetries: 1, terminal: "error" }],
  ["typesafe-cancel-body", system, [hold], { action: "abort-on-head", terminal: "aborted" }],
  ["typesafe-reject-on-error", system, [http(503, { "retry-after": "0" }, "after-observer"), systemResponse],
    { action: "reject-on-head", maxRetries: 1, terminal: "error", attempts: 1 }],
  ["typesafe-slow-observer", system, [systemResponse],
    { action: "slow-response", timeoutMs: 250, terminal: "error" }],
  ["openrouter-system-one", system, [ok({ ...systemReply, answers: { ...classifierAnswers, effort: { type: "noul" } },
    usage: { ...classificationUsage, cost: 0.001, is_byok: true,
      cost_details: { upstream_inference_cost: null,
        upstream_inference_prompt_cost: 0.01, upstream_inference_completions_cost: 0.035 } },
  }, "after-observer")], { provider: "openrouter", context: withImages, terminal: "error" }],
  ["cloudflare-clef", workers, [ok({ success: true, result: systemReply }, "after-observer")],
    { entry: "lazy", context: { ...classifierContext, images: [png, webp] } }],
  ["cloudflare-jev", workers, [ok({ success: true, result: { state: "Completed", result: systemReply } }, "after-observer")],
    { modelId: "typesafe/jev", context: withImages }],
  ["cloudflare-image-limit", workers, [], { context: { ...classifierContext, images: Array(5).fill(png) }, terminal: "error" }],
  ["cloudflare-envelope-error", workers, [ok({ success: false, errors: [{ message: "upstream-private-fixture" }] }, "after-observer")],
    { terminal: "error" }],
  ["decisions-retry", decisions, [http(503, { "retry-after": "0" }, "after-observer"), ok(decisionsReply, "after-observer")],
    { entry: "lazy", maxRetries: 2, context: withImages }],
  ["decisions-refusal", decisions, [ok({ ...decisionsReply, answers: [{ name: "quality", type: "refusal" }] }, "after-observer")],
    { terminal: "error" }],
  ["decisions-504", decisions, [http(504, {}, "after-observer")], { maxRetries: 2, terminal: "error" }],
  ["decisions-image-limit", decisions, [], { context: { ...classifierContext, images: Array(129).fill(png) }, terminal: "error" }],
  ["pi-decision-lazy", gateway, [ok(decisionFixture.reply, "after-observer")],
    { entry: "lazy", context: decisionFixture.context }],
  ["llama-labels", llama, Array(3).fill(llamaResponse), { entry: "lazy" }],
  ["llama-retry-readout", llama, [http(503, { "retry-after-ms": "1" }, "after-observer"),
    ok(completion([[65, -1.1]]), "after-observer"), llamaResponse],
    { maxRetries: 1, context: { ...classifierContext, questions: { quality: questions.quality } } }],
  ["llama-malformed-json", llama, [{ ...cut, control: "after-observer" }],
    { maxRetries: 1, context: { ...classifierContext, questions: { quality: questions.quality } }, terminal: "error" }],
  ["llama-slow-observer", llama, [llamaResponse],
    { action: "slow-response", timeoutMs: 250, terminal: "error" }],
];

// Each remaining classifier protocol crosses both published API subpaths.
// On Rust the lazy case is a registered adapter whose work starts when polled.
for (const [name, api, reply, context] of [
  ["typesafe", system, systemResponse, withImages],
  ["workers", workers, ok({ success: true, result: systemReply }, "after-observer"), withImages],
  ["decisions", decisions, ok(decisionsReply, "after-observer"), withImages],
  ["pi-decision", gateway, ok(decisionFixture.reply, "after-observer"), decisionFixture.context],
]) {
  for (const entry of ["direct", "lazy"]) {
    const options = { entry, context, rustEntry: entry, sessionless: true };
    cases.push(
      [`${name}-${entry}-entry`, api, [reply], options],
      [`${name}-${entry}-entry-error`, api, [http(400, {}, "after-observer")], { ...options, terminal: "error" }],
      [`${name}-${entry}-entry-cancel-body`, api, [hold],
        { ...options, action: "abort-on-head", terminal: "aborted" }],
    );
  }
}

function tokenize(content) {
  if (content === "\nYes") return [10, 300];
  if (content === "\nNo") return [10, 301];
  return Array.from(content, (character) => character.codePointAt(0));
}

let active;
const server = createServer(async (request, response) => {
  const run = active;
  try {
    const bodyText = await text(request);
    const body = JSON.parse(bodyText);
    assert.equal(request.method, "POST");
    assert.equal(request.headers.authorization, "Bearer fixture-key");
    assert.match(request.headers["content-type"], /^application\/json\b/);
    assert.equal(request.headers["x-fixture-option"], "request");
    run.requests.push({ method: request.method, path: request.url, headers: request.headers, body, bodyText });
    if (run.model.api === llama && ["/tokenize", "/apply-template"].includes(request.url)) {
      const setup = request.url === "/tokenize" ? { tokens: tokenize(body.content) } : { prompt: "fixture-prompt<think>" };
      response.writeHead(200, { "content-type": "application/json", "x-fixture-attempt": "setup", connection: "close" });
      response.end(JSON.stringify(setup));
      return;
    }
    assert.equal(request.url, run.route);
    const index = run.attempts.length;
    const step = run.steps[index] ?? http(400);
    const marker = String(index + 1);
    const attempt = { number: marker, status: step.status, observedBeforeBody: null, disconnected: null };
    run.attempts.push(attempt);
    run.times.push(performance.now());
    const bytes = Buffer.from(step.raw ?? JSON.stringify(step.body));
    const send = (beforeObserver) => {
      clearTimeout(run.gates.get(marker)?.timer);
      run.gates.delete(marker);
      if (step.control === "after-observer") attempt.observedBeforeBody = beforeObserver;
      response.end(bytes);
    };
    if (step.control === "after-observer") {
      const timer = setTimeout(() => send(false), 650);
      run.gates.set(marker, { timer, send });
    }
    response.writeHead(step.status, {
      "content-type": "application/json", "content-length": step.control === "hold" ? 4096 : bytes.length,
      "x-fixture-attempt": marker, connection: "close", ...step.headers,
    });
    if (step.control === "hold") {
      let closed;
      run.closures.push(new Promise((done) => { closed = done; }));
      response.on("close", () => {
        attempt.disconnected = !response.writableEnded;
        closed();
      });
      response.flushHeaders();
      if (run.action === "abort-in-flight") run.abort();
    } else if (step.control === "after-observer") {
      response.flushHeaders();
    } else {
      send(null);
    }
  } catch (error) {
    run.peerErrors.push(String(error));
    response.destroy();
  }
});

function event(run, kind, value) {
  run.events.push([kind, value]);
  if (kind === "response") run.gates.get(value[1])?.send(true);
}

async function pi(run, model, context, configuration) {
  const abort = new AbortController();
  run.abort = () => abort.abort();
  const options = {
    apiKey: "fixture-key", headers: { "X-Fixture-Option": "request" }, signal: abort.signal,
    maxRetries: configuration.maxRetries, maxRetryDelayMs: configuration.maxRetryDelayMs,
    timeoutMs: configuration.timeoutMs,
    sessionId: model.api === gateway && !configuration.sessionless ? "fixture-session" : undefined,
    onPayload(body) {
      event(run, "payload", null);
      return { ...body, fixture_hook: "applied" };
    },
    async onResponse({ status, headers }) {
      event(run, "response", [status, headers["x-fixture-attempt"] ?? null]);
      if (run.action === "slow-response") {
        await new Promise((done) => setTimeout(done, 400));
        event(run, "observer-settled", null);
      }
      if (run.action === "abort-on-head") abort.abort();
      if (run.action === "reject-on-head") throw new Error("fixture observer rejected");
    },
  };
  const operation = model.type === "image" ? "generateImages" : "classify";
  if (run.entry === "compat") return (await load("compat"))[operation](model, context, options);
  if (run.entry === "direct") return (await load(`api/${model.api}`))[operation](model, context, options);
  const implementation = (await load(`api/${model.api}.lazy`))[lazyFactories[model.api]]();
  if (run.entry === "lazy") return implementation[operation](model, context, options);
  const models = createModels({ authContext: { env: async () => undefined, fileExists: async () => false } });
  models.setProvider(createProvider({
    id: model.provider, models: [model], baseUrl: model.baseUrl,
    auth: { apiKey: { name: "Fixture key", resolve: async ({ credential }) =>
      credential && { auth: { apiKey: credential.key }, source: "API key" } } },
    [model.type === "image" ? "images" : "classifiers"]: { [model.api]: implementation },
  }));
  return models[operation](models.getModelOfType(model.type, model.provider, model.id), context, options);
}

async function rust(run, configuration) {
  const child = spawn(binary, ["--ignored", "--exact", "paired_image_classifiers::observe_operations", "--nocapture"], {
    env: { ...process.env, OPI_PAIRED_OPERATION: JSON.stringify(configuration) },
  });
  run.abort = () => child.stdin.end("abort\n");
  if (run.action !== "abort-in-flight") child.stdin.end();
  let result;
  const stdout = [];
  function record(line) {
    stdout.push(line);
    const match = line.match(/^OPERATION ([\w-]+) (.+)$/s);
    if (!match) return;
    const value = JSON.parse(match[2]);
    if (match[1] === "result") result = value;
    else event(run, match[1], value);
  }
  // JSON strings may carry U+2028; only LF delimits output records.
  let pending = "";
  child.stdout.setEncoding("utf8").on("data", (chunk) => {
    const lines = (pending + chunk).split("\n");
    pending = lines.pop();
    for (const line of lines) record(line.trimEnd());
  });
  const [[code], stderr] = await Promise.all([once(child, "close"), text(child.stderr)]);
  assert.ok(code === 0 && result, JSON.stringify({ code, stdout, stderr }));
  run.process = { code, stdout, stderr };
  return result;
}

async function execute(name, api, steps, options, runner) {
  const [provider, id, basePath, suffix] = catalog[api];
  const { port } = server.address();
  const model = {
    type: api === image ? "image" : "classifier", api, provider: options.provider ?? provider,
    // Pi caches token IDs across calls by server and model. Give each cold
    // llama scenario its own model ID while sharing a server across runtimes.
    id: options.modelId ?? (api === llama ? `${id}-${name}` : id),
    name: "Fixture model", baseUrl: `http://127.0.0.1:${port}${basePath}`,
    input: api === llama ? ["text"] : ["text", "image"], contextWindow: 1_000_000,
    cost: { input: 2, output: 8, cacheRead: 0.5, cacheWrite: 1 },
    headers: { "x-fixture-option": "model" },
  };
  if (api === image) model.output = options.imageOnly ? ["image"] : ["image", "text"];
  const context = options.context ?? (api === image ? imageContext : classifierContext);
  const configuration = { model, context, maxRetries: options.maxRetries ?? 0,
    rustEntry: options.rustEntry, sessionless: options.sessionless,
    maxRetryDelayMs: options.maxRetryDelayMs, action: options.action ?? "none", timeoutMs: options.timeoutMs ?? 4000 };
  const run = {
    name, model, route: api === llama ? suffix : basePath + suffix, entry: options.entry ?? "direct",
    steps, action: configuration.action, requests: [], events: [], attempts: [], times: [],
    gates: new Map(), closures: [], peerErrors: [],
  };
  active = run;
  const result = await (runner === "pi" ? pi(run, model, structuredClone(context), configuration) : rust(run, configuration));
  await Promise.all(run.closures);
  assert.deepEqual(run.peerErrors, [], `${name}/${runner} peer`);
  for (const { timer } of run.gates.values()) clearTimeout(timer);
  return { model, context, entry: run.entry, result, requests: run.requests, events: run.events,
    attempts: run.attempts, retryIntervalsMs: run.times.slice(1).map((time, index) => time - run.times[index]),
    process: run.process };
}

server.listen(0, "127.0.0.1");
await once(server, "listening");
const report = [];
try {
  for (const [name, api, steps, options] of cases) {
    const planned = steps.slice(0, options.attempts);
    const expected = {
      terminal: options.terminal ?? "stop", attempts: planned.length, minimumRetryMs: options.minimumRetryMs,
      statuses: planned.map((step) => step.status),
      responseEvents: planned.flatMap((step, index) =>
        api === image && (step.control === "hold" || step === cut) ? [] : [[step.status, String(index + 1)]]),
    };
    // Both runtimes speak to the same listening peer, with a fresh script and attempt ledger for each execution.
    const upstream = await execute(name, api, steps, options, "pi");
    const candidate = await execute(name, api, steps, options, "rust");
    report.push({ name, expected, pi: upstream, rust: candidate });
  }
  console.log(JSON.stringify(report));
} finally {
  server.closeAllConnections();
  server.close();
}
