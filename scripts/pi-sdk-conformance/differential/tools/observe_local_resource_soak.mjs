import assert from "node:assert/strict";
import { createInterface } from "node:readline";
import { join } from "node:path";
import { pathToFileURL } from "node:url";
import { checkpoint, emit, scope, trackResources, turn, witness } from "./transport_soak_common.mjs";

const importer = pathToFileURL(join(process.argv[2], "node_modules", "package.json")).href;
const entry = import.meta.resolve("@earendil-works/pi-ai", importer);
const { createModels, cleanupSessionResources, fauxProvider, fauxAssistantMessage } = await import(entry);
globalThis.fetch = () => { throw new Error("local resource probe reached the network"); };
trackResources();

const content = "abcdefghijklmnop";
function faux(provider, pendingFetches = 0, paced = false) {
  return fauxProvider({ provider, api: `faux:resource:${provider}`,
    tokenSize: { min: 1, max: 1 }, tokensPerSecond: paced ? 1000 : undefined, deferred: { pendingFetches } });
}
const reply = () => fauxAssistantMessage(content);
const context = (key) => ({ messages: [{ role: "user", content: [{ type: "text", text: key }], timestamp: 0 }] });
function prompt(input, options) {
  const [message] = input.messages;
  assert.equal(input.messages.length, 1);
  assert.equal(message.role, "user");
  const [block] = message.content;
  assert.equal(block.type, "text");
  assert.equal(options.sessionId, block.text);
  assert.equal(options.cacheRetention, "none");
  return block.text;
}

async function one(models, provider, key, mode, replay, witnesses, signals) {
  const controller = new AbortController();
  const proof = { callbacks: 0 };
  signals.push(new WeakRef(controller.signal));
  witness(witnesses, "request_callbacks", proof);
  witness(witnesses, "caller_signal", controller.signal);
  const model = provider.getModel();
  const output = scope.run(true, () => models.streamSimple(model, context(key), {
    signal: controller.signal, cacheRetention: "none", sessionId: key,
    onResponse({ status }) { assert.equal(status, 200); assert.equal(++proof.callbacks, 1); },
  }));
  witness(witnesses, "stream", output);
  const { promise: terminalReady, resolve: finish } = Promise.withResolvers();
  if (mode === "stop" || mode === "unread") {
    // Observe publication to the queue without invoking its iterator or result.
    const push = output.push;
    output.push = function (event) {
      push.call(this, event);
      if (event.type === "error" || event.type === "done") finish(event.reason);
    };
  }
  const trace = [];
  let text = "", terminal;
  const observe = (event) => {
    assert.equal(terminal, undefined);
    trace.push(event.type);
    if (event.type === "text_delta") {
      text += event.delta;
      if (mode === "cancel") controller.abort();
    }
    if (event.type === "text_end") assert.equal(event.content, text);
    if (event.type === "error" || event.type === "done") terminal = event;
  };
  if (mode !== "unread") {
    for await (const event of output) {
      observe(event);
      if (mode === "stop" && event.type === "text_delta") break;
    }
  }
  if (mode === "stop" || mode === "unread") {
    assert.equal(await terminalReady, "stop");
    if (!replay) return { trace, delivered: "abandoned", callbacks: proof.callbacks };
    for await (const event of output) observe(event);
  }
  const result = await output.result();
  witness(witnesses, "result", result);
  assert.ok(terminal);
  assert.equal(terminal.message ?? terminal.error, result);
  assert.equal(result.stopReason, terminal.reason);
  assert.deepEqual([result.provider, result.model, result.api], [model.provider, model.id, model.api]);
  if (text) assert.deepEqual(result.content.map(({ type, text }) => [type, text]), [["text", text]]);
  else assert.equal(result.content.length, 0);
  return { trace, text, stop: result.stopReason, delivered: "message", callbacks: proof.callbacks };
}

async function sample(models, provider, { mode, count, concurrency, key_prefix, replay }) {
  const expected = new Set(Array.from({ length: count }, (_, index) => `${key_prefix}/${index}`));
  provider.setResponses(Array.from({ length: count }, () => (input, options) => {
    assert.ok(expected.delete(prompt(input, options)));
    if (mode === "error") throw new Error("controlled Faux failure");
    return reply();
  }));
  const prior = provider.state.callCount;
  let next = 0, first, active = 0, peak = 0;
  const witnesses = [], signals = [];
  await Promise.all(Array.from({ length: concurrency }, async () => {
    while (next < count) {
      const key = `${key_prefix}/${next++}`;
      peak = Math.max(peak, ++active);
      const result = await one(models, provider, key, mode, replay, witnesses, signals);
      active--;
      if (first === undefined) first = result;
      else assert.deepEqual(result, first);
    }
  }));
  assert.equal(provider.getPendingResponseCount(), 0);
  assert.equal(provider.state.callCount - prior, count);
  assert.equal(expected.size, 0);
  cleanupSessionResources();
  return { count, peak, sample: first, resources: await checkpoint(witnesses, signals, 10) };
}

function retainFactory(provider, witnesses) {
  const proof = {};
  witness(witnesses, "request_callbacks", proof);
  provider.setResponses([() => {
    assert.ok(proof);
    return reply();
  }]);
}

async function collect() {
  for (let i = 0; i < 4; i++) {
    await turn();
    globalThis.gc();
    await turn();
  }
}

function churnProviders(models, witnesses, count) {
  const shared = faux("shared");
  retainFactory(shared, witnesses);
  for (let i = 0; i < count; i++) models.setProvider(shared.provider);
  for (let i = 0; i < count; i++) {
    const id = `rotation-${i}`;
    const provider = faux(id);
    retainFactory(provider, witnesses);
    models.setProvider(provider.provider);
    models.deleteProvider(id);
    assert.equal(models.getProvider(id), undefined);
  }
}

async function registrations(count) {
  const models = createModels();
  const witnesses = [];
  churnProviders(models, witnesses, count);
  assert.ok(models.getProvider("shared"));
  await collect();
  const while_registered = witnesses.filter(([, ref]) => ref.deref() !== undefined).length;
  models.clearProviders();
  cleanupSessionResources();
  const after = models.getProviders().map(({ id }) => id);
  // Observe emitted release JS bookkeeping to explain the upstream metadata
  // retention separately from live provider/factory objects.
  const historical_generations = models.refreshGenerations.size;
  return { same: count, unique: count, while_registered, after, historical_generations,
    resources: await checkpoint(witnesses, [], 10) };
}

async function submitOne(models, provider, index, key, witnesses, executions) {
  const proof = { callbacks: 0 };
  witness(witnesses, "request_callbacks", proof);
  provider.setResponses([index % 4 === 0 ? reply() : (input, options) => {
    assert.equal(prompt(input, options), key);
    executions.count++;
    return reply();
  }]);
  const model = provider.getModel();
  const submission = await scope.run(true, () => models.complete(model, context(key), {
    deferred: true, cacheRetention: "none", sessionId: key,
    onResponse({ status }) { assert.equal(status, 200); assert.equal(++proof.callbacks, 1); },
  }));
  assert.equal(submission.stopReason, "deferred");
  assert.equal(proof.callbacks, 1);
  const serialized = JSON.stringify(submission.deferred);
  const handle = JSON.parse(serialized);
  const pending = await models.fetchDeferred(model, handle);
  assert.equal(pending.stopReason, "deferred");
  assert.deepEqual(pending.deferred, handle);
  if (index % 4 === 2) {
    const ready = await models.fetchDeferred(model, handle);
    assert.equal(ready.stopReason, "stop");
    assert.deepEqual(ready.content, [{ type: "text", text: content }]);
    const replayed = await models.fetchDeferred(model, handle);
    assert.deepEqual(replayed.content, ready.content);
    assert.deepEqual(replayed.usage, ready.usage);
  } else if (index % 4 === 3) {
    await models.cancelDeferred(model, handle);
    assert.equal((await models.fetchDeferred(model, handle)).stopReason, "error");
  }
  return serialized;
}

async function deferred(count, prefix) {
  let provider = faux("deferred", 1);
  const models = createModels();
  models.setProvider(provider.provider);
  const witnesses = [], handles = [];
  const executions = { count: 0 };
  for (let i = 0; i < count; i++) {
    handles.push(await submitOne(models, provider, i, `${prefix}/${i}`, witnesses, executions));
  }
  cleanupSessionResources(`${prefix}/0`);
  cleanupSessionResources();
  await collect();
  const held = [0, 0, 0, 0];
  for (const [index, [, ref]] of witnesses.entries()) if (ref.deref()) held[index % 4]++;
  handles.length = 0;
  models.clearProviders();
  provider = undefined;
  return { count, held, factory_runs: executions.count, resources: await checkpoint(witnesses, [], 10) };
}

const normal = faux("faux");
const cancel = faux("faux-cancel", 0, true);
const models = createModels();
models.setProvider(normal.provider);
models.setProvider(cancel.provider);
emit({ entry });
for await (const line of createInterface({ input: process.stdin, crlfDelay: Infinity })) {
  const command = JSON.parse(line);
  if (command.op === "sample") emit(await sample(models, command.mode === "cancel" ? cancel : normal, command));
  else if (command.op === "registrations") emit(await registrations(command.count));
  else if (command.op === "deferred") emit(await deferred(command.count, command.key_prefix));
  else if (command.op === "baseline") emit(await checkpoint([], [], 10));
  else {
    assert.equal(command.op, "finish");
    emit({ finished: true });
    break;
  }
}
