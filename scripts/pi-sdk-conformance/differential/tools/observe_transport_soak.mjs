import assert from "node:assert/strict";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { pathToFileURL } from "node:url";
import { checkpoint, emit, scope, text, trackResources, turn, witness } from "./transport_soak_common.mjs";

const pkg = "@earendil-works/pi-ai";
const importer = pathToFileURL(join(process.argv[2], "node_modules", "package.json")).href;
const entry = import.meta.resolve(pkg, importer);
const { createModels, createProvider, cleanupSessionResources } = await import(entry);
trackResources();

function hasText(value, expected) {
  if (value === expected) return true;
  return value != null && typeof value === "object" && Object.values(value).some((part) => hasText(part, expected));
}

const meaning = (usage) => [usage.input, usage.output, usage.cacheRead, usage.cacheWrite, usage.totalTokens ?? null];

function readEvent(event, key, chunks) {
  switch (event.type) {
    case "start": return ["start"];
    case "text_start":
      assert.equal(event.contentIndex, 0);
      return ["text_start"];
    case "text_delta":
      assert.equal(event.contentIndex, 0);
      assert.equal(event.delta, text(key, chunks.length));
      chunks.push(event.delta);
      return ["text_delta"];
    case "text_end":
      assert.equal(event.contentIndex, 0);
      assert.equal(event.content, chunks.join(""));
      return ["text_end"];
    case "done": return ["done", event.reason];
    case "error": return ["error", event.reason];
    default: throw new Error(`unexpected event ${event.type}`);
  }
}

async function configure(fixture) {
  const { route } = fixture;
  assert.match(route.base, /^https?:\/\/127\.0\.0\.1:\d+(?:\/|$)/);
  const api = await import(import.meta.resolve(`${pkg}/api/${route.api}`, importer));
  const model = {
    id: route.model, name: route.model, provider: route.provider, api: route.api, baseUrl: route.base,
    reasoning: false, input: ["text"], contextWindow: 128000, maxTokens: 4096,
    cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
  };
  const bedrock = route.family === "bedrock";
  const models = createModels();
  models.setProvider(createProvider({
    id: route.provider, models: [model], api: { stream: api.stream, streamSimple: api.streamSimple },
    auth: { apiKey: { name: "Synthetic loopback credentials",
      resolve: async () => ({ auth: bedrock ? {} : { apiKey: route.key } }) } },
  }));
  const env = bedrock ? {
    ...(route.http2 ? {} : { AWS_BEDROCK_FORCE_HTTP1: "1" }), AWS_ACCESS_KEY_ID: "Q05FIXTUREACCESS",
    AWS_SECRET_ACCESS_KEY: "q05-fixture-secret", AWS_SESSION_TOKEN: "q05-fixture-session",
    AWS_REGION: "us-west-2",
  } : undefined;
  return async ({ mode, replay }, key, witnesses, signals) => {
    const controller = new AbortController();
    signals.push(new WeakRef(controller.signal));
    witness(witnesses, "caller_signal", controller.signal);
    const { promise: finishedRaw, resolve: finishRaw } = Promise.withResolvers();
    const { promise: release, resolve: unblock } = Promise.withResolvers();
    const proof = { payload: 0, response: [], raw: 0, rawText: 0 };
    witness(witnesses, "request_callbacks", proof);
    const stream = scope.run(true, () => models.streamSimple(model, { messages: [{
      role: "user", content: [{ type: "text", text: key }], timestamp: 0,
    }] }, {
      signal: controller.signal, maxTokens: fixture.max_tokens, maxRetries: 0,
      cacheRetention: "none", sessionId: key, headers: { "x-opi-fixture-session": key },
      transport: route.transport ?? "sse", env,
      onPayload() { proof.payload++; },
      onResponse({ status }) { proof.response.push(status); },
      async onProviderStreamEvent(raw) {
        proof.raw++;
        if (proof.rawText < fixture.text_chunks && hasText(raw, text(key, proof.rawText))) {
          if (mode === "stop" && proof.rawText === 1) await release;
          if (++proof.rawText === fixture.text_chunks) finishRaw();
        }
      },
    }));
    witness(witnesses, "stream", stream);
    const trace = [];
    const chunks = [];
    let iter;
    if (mode !== "unread") {
      iter = stream[Symbol.asyncIterator]();
      for (;;) {
        const { done, value } = await iter.next();
        assert.equal(done, false, "started public event sequence");
        assert.notEqual(value.type, "error", value.error?.errorMessage);
        trace.push(readEvent(value, key, chunks));
        if (value.type === "text_delta" || (mode === "cancel" && route.cancel_on_start && value.type === "start")) break;
      }
      if (mode === "cancel") controller.abort();
      if (mode === "stop") {
        await iter.return();
        unblock();
        iter = undefined;
      }
    }
    if (mode === "stop" || mode === "unread") {
      await finishedRaw;
      await turn();
      assert.equal(proof.rawText, fixture.text_chunks);
      if (!replay) return { trace, delivered: "abandoned", raw_text: proof.rawText, payload: proof.payload };
      iter = stream[Symbol.asyncIterator]();
    }
    let terminal;
    for (;;) {
      const { done, value } = await iter.next();
      if (done) break;
      assert.equal(terminal, undefined, "events after terminal");
      trace.push(readEvent(value, key, chunks));
      if (value.type === "done" || value.type === "error") terminal = value;
    }
    const result = await stream.result();
    witness(witnesses, "result", result);
    assert.ok(terminal !== undefined);
    assert.equal(result, terminal.message ?? terminal.error);
    assert.equal(result.stopReason, terminal.reason);
    assert.deepEqual([result.provider, result.model, result.api], [route.provider, route.model, route.api]);
    const length = mode === "cancel" && route.cancel_on_start ? 0 : mode === "error" || mode === "cancel" ? 1 : fixture.text_chunks;
    assert.equal(chunks.length, length);
    assert.deepEqual(result.content.map(({ type, text }) => [type, text]), length ? [["text", chunks.join("")]] : []);
    assert.equal(Boolean(result.errorMessage), mode === "error" || mode === "cancel");
    return { trace, delivered: "message", raw_text: proof.rawText, raw_count: proof.raw, payload: proof.payload,
      response: proof.response, usage: meaning(result.usage), result_provider: result.provider,
      raw_stop: result.rawStopReason ?? null };
  };
}

let fixture, consume;
emit({ entry });
for await (const line of createInterface({ input: process.stdin, crlfDelay: Infinity })) {
  const command = JSON.parse(line);
  if (command.op === "configure") {
    fixture = command;
    consume = await configure(fixture);
    emit({ ready: true });
  } else if (command.op === "sample") {
    const { concurrency, count, key_prefix } = command;
    const witnesses = [], signals = [];
    let next = 0, active = 0, peak = 0, sample;
    await Promise.all(Array.from({ length: concurrency }, async () => {
      while (next < count) {
        const i = next++;
        peak = Math.max(peak, ++active);
        const result = await consume(command, `${key_prefix}/${i}`, witnesses, signals);
        active--;
        if (sample === undefined) sample = result;
        else assert.deepEqual(result, sample);
      }
    }));
    await cleanupSessionResources();
    emit({ count, peak, sample, resources: await checkpoint(witnesses, signals, fixture.cleanup_deadline_seconds) });
  } else if (command.op === "baseline" || command.op === "release") {
    if (command.op === "release") consume = undefined;
    emit(await checkpoint([], [], fixture.cleanup_deadline_seconds));
  } else {
    assert.equal(command.op, "finish");
    emit({ finished: true });
    break;
  }
}
