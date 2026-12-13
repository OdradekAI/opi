import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { dirname, join } from "node:path";
import { pathToFileURL } from "node:url";

const [snapshot, input, peer] = process.argv.slice(2);
const origin = new URL(peer);
assert.equal(origin.protocol, "http:");
assert.equal(origin.hostname, "127.0.0.1");
assert.equal(origin.origin, peer);
const importer = pathToFileURL(join(dirname(snapshot), "package.json")).href;
const load = (suffix = "") => import(import.meta.resolve("@earendil-works/pi-ai" + suffix, importer));
const [root, providers, native, lazy, chat, transcript] = await Promise.all([
	load(), load("/providers/mistral"), load("/api/mistral-conversations"),
	load("/api/mistral-conversations.lazy"), load("/api/openai-completions"), load("/utils/transcript"),
]);
const fixture = JSON.parse(await readFile(input, "utf8"));
const builtin = providers.mistralProvider();
const zeroUsage = { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, totalTokens: 0,
	cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 } };

function context(row) {
	const messages = row.history ? structuredClone(fixture.history.messages) : [{ role: "user", content: "Continue" }];
	for (const [index, msg] of messages.entries()) {
		msg.timestamp = index + 1;
		if (msg.role === "assistant") msg.usage = structuredClone(zeroUsage);
		if (msg.role === "toolResult") msg.isError ??= false;
	}
	const tool = { ...fixture.tool };
	if (row.strict) tool.constrainedSampling = { type: "json_schema", strict: row.strict };
	return {
		messages,
		...(row.history ? { systemPrompt: fixture.history.systemPrompt } : {}),
		...(row.tool ? { tools: [tool] } : {}),
	};
}

function normalizeBlocks(blocks) {
	return blocks.map((block) => {
		if (block.type === "toolCall") {
			const { id, name, arguments: args, argumentsError } = block;
			return { type: "toolCall", id, name, arguments: args, invalid: argumentsError !== undefined };
		}
		return { type: block.type, [block.type]: block[block.type] };
	});
}

async function observe(row) {
	const entry = row.entry ?? "simple";
	const baseUrl = peer + "/" + row.id + (row.baseSuffix ?? "");
	const modelId = fixture.models[row.model ?? (entry === "chat" ? "chat" : "mapped")];
	const published = builtin.getModels().find((model) => model.id === modelId);
	assert.ok(published);
	let model = { ...published, baseUrl };
	if (row.model === "mapless") delete model.thinkingLevelMap;
	if (row.modelStrict || row.nativeSystem) {
		model.compat = { ...model.compat, supportsStrictMode: row.modelStrict,
			supportsMidConvoSystemMessages: row.nativeSystem };
	}
	if (entry === "chat") {
		// Explicit compatibility profile, since the stock Pi provider is native Mistral.
		model = { ...model, baseUrl: baseUrl + "/v1", api: "openai-completions", reasoning: false, input: ["text"],
			contextWindow: 128000, maxTokens: 8192, cost: zeroUsage.cost, compat: undefined };
	}
	if (["overrides", "remove"].includes(row.headers)) {
		model.headers = { "X-Affinity": "model-affinity", "X-Fixture-Drop": "remove-me",
			"X-Fixture-Keep": "model-keep" };
	}
	if (["direct-case", "direct-remove"].includes(row.headers)) {
		model.headers = { "X-Affinity": "model-first", "x-affinity": "model-last" };
	}
	const models = root.createModels();
	const customProvider = root.createProvider({
		id: "mistral", baseUrl, models: [model], auth: builtin.auth,
		api: { [model.api]: entry === "chat" ? chat : lazy.mistralConversationsApi() },
	});
	models.setProvider(entry === "builtin" ? builtin : customProvider);
	const controller = new AbortController();
	const phases = [], payloads = [], chunks = [], events = [];
	const options = {
		maxTokens: row.maxTokens === null ? undefined : 96,
		temperature: 0.25, maxRetries: 0, sessionId: row.session, cacheRetention: row.cacheRetention,
		timeoutMs: row.timeout ? 140 : 5000, signal: controller.signal, reasoning: row.thinking,
		toolChoice: row.toolChoice, promptMode: row.promptMode, reasoningEffort: row.effort,
		env: row.auth === "absent" ? {} : { MISTRAL_API_KEY: "fixture-mistral-env" },
		apiKey: row.auth === "request" ? "fixture-mistral-request" : undefined,
		headers: row.headers === "overrides" ? { "x-affinity": "call-affinity", "x-fixture-drop": null } :
			row.headers === "remove" ? { "x-affinity": null } :
			row.headers === "direct-remove" ? { "X-Affinity": "call-first", "x-affinity": null } :
			row.headers === "protected" ? { authorization: "Bearer fixture-mistral-header" } : undefined,
		identity: row.headers === "overrides" ? { userAgent: { custom: "fixture-mistral-client/1" } } : undefined,
		fetch(url, init) {
			const destination = new URL(url);
			if (entry === "builtin") {
				assert.equal(destination.origin, "https://api.mistral.ai");
				destination.hostname = origin.hostname;
				destination.port = origin.port;
				destination.protocol = origin.protocol;
				destination.pathname = "/" + row.id + destination.pathname;
			}
			assert.equal(destination.origin, origin.origin);
			return fetch(destination, init);
		},
		onPayload(payload) {
			phases.push(["payload"]);
			payloads.push(structuredClone(payload));
			if (row.payload === "reject") throw new Error("synthetic payload rejection");
			if (row.payload === "replace") return { ...payload, temperature: 0.5 };
		},
		onResponse(response) {
			phases.push(["response", response.status, response.headers["x-mistral-fixture"] ?? null]);
			if (row.cancel === "response") controller.abort();
		},
		onProviderStreamEvent(chunk) {
			phases.push(["raw"]);
			chunks.push(structuredClone(chunk));
			if (row.observer === "reject" && chunks.length === 2) throw new Error("synthetic raw rejection");
		},
	};
	if (row.cancel === "before") controller.abort();
	let result, syncError = null;
	try {
		const ctx = context(row);
		const stream = entry === "direct" ? native.stream(model, transcript.normalizeContext(ctx), options) :
			entry === "direct-simple" ? native.streamSimple(model, transcript.normalizeContext(ctx), options) :
			entry === "native" ? models.stream(model, ctx, options) : models.streamSimple(
				entry === "builtin" ? published : model, ctx, options);
		for await (const event of stream) {
			const content = event.type === "toolcall_end" ? normalizeBlocks([event.toolCall])[0] :
				event.delta ?? event.content ?? event.reason ?? null;
			events.push([event.type, event.contentIndex ?? null, content]);
			phases.push(["event", event.type]);
			if (row.cancel === "start" && event.type === "start") controller.abort();
			if (row.cancel === "delta" && event.type === "text_delta") controller.abort();
		}
		result = await stream.result();
	} catch (error) {
		syncError = error.message;
	}
	const cleanup = ["response", "delta", "start"].includes(row.cancel)
		? await fetch(peer + "/cleanup/" + row.id).then((response) => response.json())
		: null;
	const usage = result?.usage;
	return {
		id: row.id, phases, payloads, chunks, events, syncError, cleanup,
		result: result ? {
			api: result.api, provider: result.provider, model: result.model, content: normalizeBlocks(result.content),
			usage: [usage.input, usage.output, usage.cacheRead, usage.cacheWrite, usage.totalTokens],
			cost: usage.cost.total, stop: result.stopReason, rawStop: result.rawStopReason ?? null,
			responseId: result.responseId ?? null, error: result.errorMessage ?? null,
		} : null,
	};
}

const cases = [];
for (const row of fixture.cases) cases.push(await observe(row));
console.log(JSON.stringify({
	public: {
		native: Object.keys(native).sort(), lazy: Object.keys(lazy).sort(),
		factory: Object.keys(providers).sort(), provider: builtin.id, baseUrl: builtin.baseUrl,
		catalog: builtin.getModels().map(({ id, api }) => [id, api]).sort(),
	},
	cases,
}));
