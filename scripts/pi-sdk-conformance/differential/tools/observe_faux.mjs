import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { dirname, join } from "node:path";
import { pathToFileURL } from "node:url";

const [snapshot, input] = process.argv.slice(2);
const importer = pathToFileURL(join(dirname(snapshot), "package.json")).href;
const load = (suffix = "") => import(import.meta.resolve("@earendil-works/pi-ai" + suffix, importer));
const [ai, deep, compat, transcript] = await Promise.all([
	load(), load("/providers/faux"), load("/compat"), load("/utils/transcript"),
]);
const fixture = JSON.parse(await readFile(input, "utf8"));
let fetches = 0;
globalThis.fetch = () => {
	fetches++;
	throw new Error("Faux attempted to reach the network");
};

function context(name = "basic") {
	return {
		messages: fixture.prompts[name].map((message) =>
			message.role === "assistant" ? { ...ai.fauxAssistantMessage([]), ...message } : message),
	};
}

function apiLabel(api) {
	return /^faux:\d+:/.test(api) ? "generated" : api;
}

function modelInfo(model) {
	return [model.id, model.name, apiLabel(model.api), model.provider, model.baseUrl, model.reasoning,
		model.input, model.inputLimits ?? null, model.contextWindow, model.maxTokens,
		[model.cost.input, model.cost.output, model.cost.cacheRead, model.cost.cacheWrite]];
}

function handleInfo(handle) {
	if (!handle) return null;
	return [handle.provider, handle.modelId, apiLabel(handle.api), handle.pollAfterMs ?? null,
		handle.id.startsWith("deferred:")];
}

function reply(message) {
	const { usage, content } = message;
	return {
		api: apiLabel(message.api), provider: message.provider, model: message.model,
		stop: message.stopReason, error: message.errorMessage ?? null,
		content: structuredClone(content), handle: handleInfo(message.deferred),
		usage: [usage.input, usage.output, usage.cacheRead, usage.cacheWrite, usage.totalTokens],
		cost: [usage.cost.input, usage.cost.output, usage.cost.cacheRead, usage.cost.cacheWrite, usage.cost.total],
		responseId: message.responseId ?? null,
		timestamp: message.timestamp === 1234 ? message.timestamp : null,
	};
}

function eventInfo(event) {
	const message = event.partial ?? event.message ?? event.error;
	return [event.type, event.contentIndex ?? null, event.delta ?? event.content ?? event.toolCall ?? null,
		reply(message)];
}

function options(group) {
	return {
		api: group.api, provider: group.provider,
		tokenSize: group.fixed ? { min: group.fixed, max: group.fixed } : undefined,
		tokensPerSecond: group.rate,
		deferred: { pendingFetches: group.pendingFetches, pollAfterMs: group.pollAfterMs },
		models: group.models?.map((model) => ({
			id: model.id, name: model.name, reasoning: model.reasoning,
			input: model.images === false ? ["text"] : ["text", "image"],
			inputLimits: model.inputLimits, maxTokens: model.maxTokens, contextWindow: model.contextWindow,
			cost: model.cost && { input: model.cost[0], output: model.cost[1], cacheRead: model.cost[2], cacheWrite: model.cost[3] },
		})),
	};
}

async function observeGroup(group) {
	const faux = ai.fauxProvider(options(group));
	const models = ai.createModels();
	const model = faux.getModel();
	const absent = !models.getModel(model.provider, model.id);
	models.setProvider(faux.provider);
	const catalog = models.getModels(model.provider).map(modelInfo);
	const handles = new Map();
	const actions = [];
	let phases;

	const step = (spec) => {
		if (spec.factory) {
			return async (context, options, state, model) => {
				await Promise.resolve();
				phases.push(["factory", model.id, model.reasoning, options?.sessionId ?? null, options?.cacheRetention ?? null,
					options?.maxTokens ?? null, options?.temperature ?? null, options?.reasoning ?? null,
					context.messages.map((message) => message.role), state.callCount]);
				if (spec.factory === "error") throw new Error("controlled factory error");
				return ai.fauxAssistantMessage(`factory:${model.id}`);
			};
		}
		const content = spec.content?.map((block) => {
			if (block.type === "text") return ai.fauxText(block.text);
			if (block.type === "thinking") return ai.fauxThinking(block.thinking);
			return ai.fauxToolCall(block.name, block.arguments, { id: block.id });
		}) ?? spec.text;
		return ai.fauxAssistantMessage(content, {
			stopReason: spec.stop, errorMessage: spec.error, responseId: spec.responseId, timestamp: spec.timestamp,
		});
	};

	for (const action of group.actions) {
		if (action.set) {
			faux.setResponses(action.set.map(step));
			continue;
		}
		if (action.append) {
			faux.appendResponses(action.append.map(step));
			continue;
		}
		phases = [];
		const events = [];
		const controller = new AbortController();
		if (action.abort === "pre") controller.abort();
		const select = action.model ? faux.getModel(action.model) : model;
		const call = {
			signal: controller.signal, sessionId: action.session, cacheRetention: action.retention,
			maxTokens: action.maxTokens, temperature: action.temperature, reasoning: action.reasoning,
			wait: action.waitMs,
			onPayload() { phases.push(["payload"]); },
			async onResponse(meta) {
				await Promise.resolve();
				phases.push(["response", meta.status, Object.keys(meta.headers).length]);
				if (action.callbackError) throw new Error("controlled observer error");
			},
		};
		const messages = context(action.prompt);
		const stored = handles.get(action.use);
		const handle = action.badId ? { ...stored, id: "missing" } : stored;
		let result = null;
		let sameHandle = null;
		if (action.op === "cancel") {
			await models.cancelDeferred(select, handle, call);
		} else {
			const outgoing = action.op === "fetch" ? models.streamDeferred(select, handle, call) :
				action.op === "submit" ? models.streamSimple(select, messages, { ...call, deferred: true }) :
					action.mode === "native" ? models.stream(select, messages, call) :
						action.mode === "direct" ? faux.provider.stream(select, transcript.normalizeContext(messages), call) :
							models.streamSimple(select, messages, call);
			for await (const event of outgoing) {
				events.push(eventInfo(event));
				if (action.abort === event.type) controller.abort();
			}
			const message = await outgoing.result();
			if (action.save) {
				assert.ok(message.deferred, action.id);
				handles.set(action.save, message.deferred);
			}
			result = reply(message);
			if (message.deferred && stored) sameHandle = JSON.stringify(stored) === JSON.stringify(message.deferred);
		}
		actions.push({ id: action.id, phases, events, result, cause: null, remaining: faux.getPendingResponseCount(),
			state: [faux.state.callCount, faux.state.deferredFetchCount, faux.state.cancelledDeferred.map(handleInfo)],
			sameHandle });
	}

	models.deleteProvider(model.provider);
	return { id: group.id, absent, catalog, gone: !models.getModel(model.provider, model.id), actions };
}

async function publicSurface() {
	const a = ai.fauxProvider();
	const b = ai.fauxProvider();
	const blocks = [ai.fauxToolCall("a", {}), ai.fauxToolCall("a", {})];
	const legacy = compat.registerFauxProvider({ api: "fixture-compat-faux" });
	legacy.setResponses([ai.fauxAssistantMessage("legacy")]);
	const legacyReply = await compat.complete(legacy.getModel(), context());
	legacy.unregister();
	const removed = await compat.complete(legacy.getModel(), context()).catch(() => null);
	const models = ai.createModels();
	let entered = 0;
	let bothEntered;
	const enteredTwice = new Promise((resolve) => { bothEntered = resolve; });
	let release;
	const unblocked = new Promise((resolve) => { release = resolve; });
	a.setResponses([async () => {
		if (++entered === 2) bothEntered();
		await unblocked;
		return ai.fauxAssistantMessage("ready");
	}]);
	models.setProvider(a.provider);
	const queued = await models.completeSimple(a.getModel(), context(), { deferred: true });
	const fetchOptions = { wait: 0 };
	const first = models.fetchDeferred(a.getModel(), queued.deferred, fetchOptions);
	const second = models.fetchDeferred(a.getModel(), queued.deferred, fetchOptions);
	const raceTimer = setTimeout(bothEntered, 1500);
	await enteredTwice;
	clearTimeout(raceTimer);
	release();
	await Promise.all([first, second]);
	return {
		exports: Object.keys(deep).sort(),
		root: Object.keys(deep).every((name) => ai[name] === deep[name]),
		apiGenerated: apiLabel(a.api) === "generated" && apiLabel(b.api) === "generated" && a.api !== b.api,
		toolGenerated: blocks.every((block) => block.id.startsWith("tool:")) && blocks[0].id !== blocks[1].id,
		legacy: [legacyReply.content[0].text, removed?.stopReason ?? "rejected"],
		deferredParallelFactories: entered,
	};
}

const publicApi = await publicSurface();
const groups = [];
for (const group of fixture.groups) groups.push(await observeGroup(group));
console.log(JSON.stringify({ public: publicApi, groups, fetches }));
