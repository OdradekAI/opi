import { readFile } from "node:fs/promises";
import { dirname, join } from "node:path";
import { pathToFileURL } from "node:url";

const [snapshot, fixturePath] = process.argv.slice(2);
const root = pathToFileURL(join(dirname(snapshot), "package.json")).href;
const load = (name) => import(import.meta.resolve("@earendil-works/" + name, root));
const [{ createModels }, { Agent }, { fauxProvider, fauxAssistantMessage, fauxToolCall }] =
  await Promise.all([load("pi-ai"), load("pi-agent-core"), load("pi-ai/providers/faux")]);
const fixture = JSON.parse(await readFile(fixturePath, "utf8"));
const user = (text) => ({ role: "user", content: text, timestamp: 0 });
const text = (message) => typeof message.content === "string" ? message.content :
  message.content.filter((block) => block.type === "text").map((block) => block.text).join("");
const handle = (value) => value ? [value.provider, value.modelId, value.api, value.pollAfterMs ?? null] : null;
const errorKind = (diagnostic) => {
  if (diagnostic?.includes("Unknown faux deferred response")) return "unknown";
  if (diagnostic?.includes("was cancelled")) return "cancelled-job";
  return diagnostic ? "other" : null;
};
function assistant(message) {
  const { provider, model, api, stopReason, deferred, errorMessage, content } = message;
  const calls = content.filter((part) => part.type === "toolCall")
    .map((part) => [part.id, part.name, part.arguments]);
  return [provider, model, api, stopReason, text(message), calls, handle(deferred), errorKind(errorMessage)];
}
function history(messages) {
  return messages.map((message) => {
    if (message.role === "assistant") return ["assistant", ...assistant(message).slice(1, 6)];
    if (message.role === "system") return ["system", (message.toolsAdded ?? []).map((tool) => tool.name)];
    if (message.role === "toolResult") return ["result", message.toolCallId, message.toolName, text(message), message.isError];
    return [message.role, text(message)];
  });
}
function setup(pendingFetches = fixture.pendingFetches, models = createModels()) {
  const faux = fauxProvider({
    provider: fixture.provider, api: fixture.api, models: fixture.models,
    tokenSize: { min: 4, max: 4 }, tokensPerSecond: 4000,
    deferred: { pendingFetches, pollAfterMs: fixture.pollAfterMs },
  });
  models.setProvider(faux.provider);
  return { models, faux, records: fixture.models.map(({ id }) => models.getModel(fixture.provider, id)) };
}
const stats = (faux) => [faux.state.callCount, faux.state.deferredFetchCount,
  faux.state.cancelledDeferred.length, faux.getPendingResponseCount()];
async function countLive(ref) {
  // End the turn that held the WeakRef target before probing collection.
  for (let i = 0; i < 3; i++) {
    await new Promise(setImmediate);
    globalThis.gc();
  }
  return Number(ref.deref() !== undefined);
}
function queueWitness(faux, calls, modelId) {
  const marker = { text: "persisted" };
  faux.setResponses([() => {
    calls.push(modelId);
    return fauxAssistantMessage(marker.text);
  }]);
  return new WeakRef(marker);
}
function observer(trace, name, abort) {
  return ({ status, headers }, selected) => {
    trace.push([name, status, Object.keys(headers).length, selected.id]);
    abort?.();
  };
}
async function drain(stream, abortAfterStart) {
  const events = [];
  for await (const event of stream) {
    events.push(event.reason === undefined ? event.type : event.type + ":" + event.reason);
    if (event.type === "start") abortAfterStart?.();
  }
  const result = await stream.result();
  return { events, message: assistant(result), result };
}
const row = ({ events, message }) => [events, message];
function submit(models, model, input, options = {}) {
  return models.streamSimple(model, { messages: [user(input)] }, { deferred: true, ...options });
}

async function dispatch() {
  const { models, faux, records: [a, b] } = setup();
  const phases = [], factories = [];
  faux.setResponses(fixture.models.map(({ id }) => (ctx, options, _state, selected) => {
    factories.push([id, selected.id, selected.maxTokens, history(ctx.messages),
      options.temperature, options.maxTokens, options.sessionId]);
    return fauxAssistantMessage("ready-" + id);
  }));
  const starts = [];
  for (const model of [a, b]) {
    const options = fixture.models.find(({ id }) => id === model.id);
    starts.push(await drain(submit(models, model, "input-" + model.id, {
      maxTokens: options.limit, sessionId: "session-" + model.id, temperature: options.temperature,
      onPayload: () => phases.push("unexpected-payload"),
      onResponse: observer(phases, "submit-" + model.id),
    })));
  }
  const handles = starts.map(({ result }) => JSON.parse(JSON.stringify(result.deferred)));
  const beforeFetch = [stats(faux), factories.length];
  const fetches = [];
  const plan = [[1, 0], [0, 50], [1, 50], [0, 0], [1, 0]];
  const sameHandles = [];
  for (const [i, waitMs] of plan) {
    const name = "fetch-" + fetches.length;
    const fetched = await drain(models.streamDeferred([a, b][i], handles[i], {
      waitMs, onResponse: observer(phases, name),
    }));
    fetches.push(row(fetched));
    if (fetched.result.deferred) sameHandles.push(fetched.result.deferred.id === handles[i].id);
  }
  const ready = await models.fetchDeferred(b, handles[1], { waitMs: 0 });
  return {
    catalog: [a, b].map((model) => [model.id, model.api, model.maxTokens]),
    submit: starts.map(row), distinct: handles[0].id !== handles[1].id, beforeFetch, sameHandles,
    fetches, ready: assistant(ready), phases, factories, stats: stats(faux),
  };
}

async function cancellation() {
  const { models, faux, records: [a, b] } = setup();
  const phases = [], factories = [];
  faux.setResponses([a, b].map((model) => () => {
    factories.push(model.id);
    return fauxAssistantMessage("ready-" + model.id);
  }));
  const first = await drain(submit(models, a, "a"));
  const token = new AbortController();
  const started = await drain(submit(models, b, "b", { signal: token.signal }), () => token.abort());
  const ha = first.result.deferred, hb = started.result.deferred;
  const pre = AbortSignal.abort();
  const local = await drain(models.streamDeferred(a, ha, {
    signal: pre, onResponse: observer(phases, "pre-aborted-fetch"),
  }));
  const found = await drain(models.streamDeferred(a, ha, { waitMs: 50 }));
  const afterLocal = await drain(models.streamDeferred(a, ha));
  const forged = { ...hb, modelId: a.id };
  const wrongLookup = await drain(models.streamDeferred(a, forged, {
    onResponse: observer(phases, "sibling-lookup"),
  }));
  let rejected = false;
  try {
    await models.cancelDeferred(a, forged, { onResponse: observer(phases, "sibling-cancel") });
  } catch {
    rejected = true;
  }
  const afterForged = await drain(models.streamDeferred(b, hb));
  await models.cancelDeferred(b, hb, { onResponse: observer(phases, "cancel-b") });
  await models.cancelDeferred(b, hb);
  await models.cancelDeferred(b, { ...hb, id: "missing-job" });
  const afterRemote = await drain(models.streamDeferred(b, hb));
  const afterOtherCancel = await drain(models.streamDeferred(a, ha));
  return { started: row(started), local: row(local), found: row(found), afterLocal: row(afterLocal),
    wrongLookup: row(wrongLookup), rejected, afterForged: row(afterForged), afterRemote: row(afterRemote),
    afterOtherCancel: row(afterOtherCancel), phases, factories, stats: stats(faux) };
}

async function owner() {
  let { models, faux, records: [, model] } = setup();
  const calls = [];
  const settledWitness = queueWitness(faux, calls, model.id);
  const store = async () => {
    const submission = await drain(submit(models, model, "owner"));
    return JSON.stringify(submission.result.deferred);
  };
  const saved = await store();
  const read = () => JSON.parse(saved);
  const checks = [];
  const fetch = async (label, selected) => checks.push([label, row(await drain(models.streamDeferred(selected, read())))]);
  await fetch("from-json", model);
  models.deleteProvider(fixture.provider);
  await fetch("deleted", model);
  const other = setup(1, models);
  await fetch("other-instance", other.records[1]);
  models.setProvider(faux.provider);
  await fetch("original-instance", model);
  const ownerStats = stats(faux);
  const settledLifetime = await countLive(settledWitness);
  const pendingWitness = queueWitness(faux, calls, model.id);
  const abandoned = await store();
  const ownedByRegistry = await countLive(pendingWitness);
  models.deleteProvider(fixture.provider);
  const retainedByOwner = await countLive(pendingWitness);
  faux = null;
  return { checks, calls, stats: ownerStats, otherStats: stats(other.faux),
    settledLifetime, ownerLifetime: [ownedByRegistry, retainedByOwner, await countLive(pendingWitness)],
    handleDataSurvives: JSON.parse(abandoned).modelId === model.id };
}

async function retainedFactory() {
  const { models, faux, records: [, model] } = setup(0);
  let entered, release;
  const started = new Promise((resolve) => { entered = resolve; });
  const ready = new Promise((resolve) => { release = resolve; });
  let live = 0;
  faux.setResponses([async () => {
    live++;
    entered();
    try {
      await ready;
      return fauxAssistantMessage("factory ready");
    } finally {
      live--;
    }
  }]);
  const { result } = await drain(submit(models, model, "blocked"));
  const token = new AbortController();
  const fetching = drain(models.streamDeferred(model, result.deferred, { signal: token.signal }));
  await started;
  token.abort();
  const afterLocal = live;
  await models.cancelDeferred(model, result.deferred);
  const afterRemote = live;
  const afterCancel = await drain(models.streamDeferred(model, result.deferred));
  release();
  const first = await fetching;
  return { afterLocal, afterRemote, afterCleanup: live, first: row(first), afterCancel: row(afterCancel), stats: stats(faux) };
}

async function agentDispatch() {
  const { models, faux, records } = setup(0);
  const reads = [];
  faux.setResponses(records.map(() => (ctx, options, _state, selected) => {
    reads.push([selected.id, history(ctx.messages), options.sessionId]);
    return fauxAssistantMessage("ready-" + selected.id);
  }));
  const jobs = [];
  for (const model of records) {
    const agent = new Agent({
      initialState: { model }, sessionId: "same-provider-" + model.id,
      streamFn: (selected, context, options) => models.streamSimple(selected, context, { ...options, deferred: true }),
    });
    await agent.prompt("input-" + model.id);
    jobs.push({ model, messages: agent.state.messages });
  }
  const submissions = jobs.map(({ messages }) => history(messages));
  const handles = jobs.map(({ messages }) => messages.at(-1).deferred);
  const beforeFetch = [stats(faux), reads.length];
  const delivered = [];
  for (const i of [1, 0]) {
    delivered.push(assistant(await models.fetchDeferred(jobs[i].model, handles[i])));
  }
  return { submissions, handles: handles.map(handle), distinct: handles[0].id !== handles[1].id,
    beforeFetch, delivered, reads, stats: stats(faux) };
}

async function agentTrial(mode) {
  const { models, faux, records } = setup();
  const model = records[mode === "natural" ? 0 : 1];
  const signals = [], factories = [], requests = [];
  const isTool = mode === "tool";
  const action = {
    ...fixture.tool, label: "Record",
    async execute(id, args) {
      signals.push(["execute", id, args]);
      return { content: [{ type: "text", text: "recorded:" + args.count }], details: {} };
    },
  };
  let phase = "submit";
  let pending;
  faux.setResponses([
    (ctx, options, _state, selected) => {
      factories.push(["ready", selected.id, history(ctx.messages), options.sessionId]);
      if (isTool) {
        const call = fauxToolCall(action.name, fixture.toolCall.arguments, { id: fixture.toolCall.id });
        return { ...fauxAssistantMessage([call]), stopReason: "toolUse" };
      }
      return fauxAssistantMessage("resolved text");
    },
    ...["next", "last"].map((name) => (ctx, _options, _state, selected) => {
      requests.push([name, selected.id, history(ctx.messages)]);
      signals.push(["request", name]);
      return fauxAssistantMessage(name);
    }),
  ]);
  const agent = new Agent({
    initialState: { model, tools: isTool ? [action] : [] }, sessionId: "agent-fixture",
    streamFn(selected, ctx, options) {
      const step = phase;
      phase = "normal";
      if (step === "deliver") {
        return models.streamDeferred(selected, pending, options);
      }
      return models.streamSimple(selected, ctx, { ...options, deferred: step === "submit" });
    },
    onResponse: observer(signals, "response"),
    beforeToolCall({ args }) { signals.push(["authorize", args]); },
    finishTurn({ message, toolResults }) {
      signals.push(["finish", message.stopReason, toolResults.map((result) => result.toolCallId)]);
      if (message.stopReason === "deferred" && mode !== "natural") return { action: "end" };
    },
  });
  agent.subscribe((event) => {
    if (event.type === "message_end" && event.message.role === "assistant" && event.message.deferred) {
      pending = event.message.deferred;
      if (!isTool) {
        agent.steer(user(fixture.steering));
        agent.followUp(user(fixture.followUp));
      }
    }
    if (event.type === "message_end") signals.push(["message_end", history([event.message])[0]]);
    if (event.type === "tool_execution_start" || event.type === "tool_execution_end") {
      signals.push([event.type, event.toolCallId]);
    }
    if (event.type === "turn_start" || event.type === "agent_start" || event.type === "agent_end") signals.push([event.type]);
    if (event.type === "turn_end") signals.push([event.type, event.message.stopReason]);
  });
  await agent.prompt(fixture.prompt);
  const snapshot = () => [history(agent.state.messages), stats(faux)];
  const submitted = snapshot();
  if (mode === "natural") return { submitted, signals, factories, requests };
  const polled = await drain(models.streamDeferred(model, pending, { waitMs: 50 }));
  const ready = await drain(models.streamDeferred(model, pending, { waitMs: 0 }));
  const fetched = snapshot();
  const prefix = agent.state.messages.slice(0, -1);
  agent.state.messages = [...prefix, ready.result];
  let tailRejected = null;
  if (isTool) {
    try {
      await agent.continue();
    } catch (error) {
      if (!String(error).includes("Cannot continue from message role: assistant")) throw error;
      tailRejected = true;
    }
    agent.state.messages = prefix;
    phase = "deliver";
  }
  const installed = snapshot();
  await agent.continue();
  return { submitted, polled: row(polled), ready: row(ready), fetched, tailRejected, installed,
    resumed: snapshot(), signals, factories, requests };
}

async function agentCancellation() {
  const results = [];
  for (const mode of ["response", "start"]) {
    const { models, faux, records: [, model] } = setup(0);
    const signals = [];
    let factories = 0;
    faux.setResponses([() => { factories++; return fauxAssistantMessage("after abort"); }]);
    let displayed;
    const agent = new Agent({
      initialState: { model },
      streamFn: (selected, ctx, options) => models.streamSimple(selected, ctx, { ...options, deferred: true }),
      onResponse: observer(signals, "response", () => { if (mode === "response") agent.abort(); }),
      finishTurn({ message }) { signals.push(["finish", message.stopReason, []]); },
    });
    agent.subscribe((event) => {
      if (event.type === "message_start" && event.message.role === "assistant") {
        signals.push(["assistant_start"]);
        if (mode === "start") agent.abort();
      }
      if (event.type === "message_end" && event.message.role === "assistant") {
        displayed = event.message;
        signals.push(["assistant_end", displayed.stopReason, Boolean(displayed.deferred)]);
      }
      if (event.type === "turn_end") signals.push(["turn_end", event.message.stopReason]);
      if (event.type === "agent_end") signals.push(["agent_end"]);
    });
    await agent.prompt(fixture.prompt);
    const state = history(agent.state.messages);
    const deferred = displayed?.deferred;
    const ready = deferred ? row(await drain(models.streamDeferred(model, deferred))) : null;
    results.push({ mode, signals, state, handle: handle(deferred), ready, factories, stats: stats(faux) });
  }
  return results;
}

const result = {
  dispatch: await dispatch(),
  cancellation: await cancellation(),
  owner: await owner(),
  retainedFactory: await retainedFactory(),
  agentDispatch: await agentDispatch(),
  agentNatural: await agentTrial("natural"),
  agentText: await agentTrial("text"),
  agentTool: await agentTrial("tool"),
  agentCancellation: await agentCancellation(),
};
process.stdout.write(JSON.stringify(result) + "\n");
