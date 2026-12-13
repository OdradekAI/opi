import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { dirname, join } from "node:path";
import { pathToFileURL } from "node:url";
import { fixtureContext, fixtureMessage, fixtureUsage } from "./context_estimate_cases.mjs";

const [snapshot, input, peer] = process.argv.slice(2);
const origin = new URL(peer);
assert.equal(origin.protocol, "http:");
assert.equal(origin.hostname, "127.0.0.1");
assert.equal(origin.origin, peer);
const packageRoot = pathToFileURL(join(dirname(snapshot), "package.json")).href;
const load = (entry = "") => import(import.meta.resolve(`@earendil-works/pi-ai${entry ? `/${entry}` : ""}`, packageRoot));
const [api, root, { normalizeContext }, { clampMaxTokensToContext }, chat, responses, anthropic] = await Promise.all([
	load("utils/estimate"), load(), load("utils/transcript"), load("api/simple-options"),
	load("api/openai-completions.lazy"), load("api/openai-responses.lazy"), load("api/anthropic-messages.lazy"),
]);
const manifest = JSON.parse(await readFile(join(dirname(snapshot), "node_modules/@earendil-works/pi-ai/package.json"), "utf8"));
assert.equal(manifest.version, "1.6.1");
const fixture = JSON.parse(await readFile(input, "utf8"));
const table = (source, observe) => Object.fromEntries(Object.entries(source).map(([key, value]) => [key, observe(value, key)]));
const cost = { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 };
const adapters = {
	chat: ["openai", "openai-completions", "gpt-4o-mini", chat.openAICompletionsApi],
	responses: ["openai", "openai-responses", "gpt-4o-mini", responses.openAIResponsesApi],
	anthropic: ["anthropic", "anthropic-messages", "claude-sonnet-4-5", anthropic.anthropicMessagesApi],
};

function observed(fn) {
	try {
		const value = fn();
		return Number.isNaN(value) ? "NaN" : value;
	} catch (error) {
		if (!(error instanceof TypeError)) throw error;
		return { error: error.name };
	}
}

const utility = {
	text: table(fixture.text, api.estimateTextTokens),
	content: table(fixture.content, (blocks) => ({
		standalone: api.estimateTextAndImageContentTokens(blocks),
		user: api.estimateMessageTokens({ role: "user", content: blocks, timestamp: 1 }),
		result: api.estimateMessageTokens({
			role: "toolResult", toolCallId: "unused", toolName: "unused", isError: true, timestamp: 1,
			content: typeof blocks === "string" ? [{ type: "text", text: blocks }] : blocks,
		}),
	})),
	usage: table(fixture.usage, (spec) => observed(() => api.calculateContextTokens(fixtureUsage(spec)))),
	message: table(fixture.messages, (_, id) => api.estimateMessageTokens(fixtureMessage(fixture, id))),
	history: table(fixture.histories, (_, id) => {
		const normalized = normalizeContext(fixtureContext(fixture, id));
		const wrapper = observed(() => api.estimateContextTokens(normalized));
		assert.deepEqual(wrapper, observed(() => api.estimateContextTokens(normalized.messages)));
		return wrapper;
	}),
};

async function send(test, id, history, feed) {
	const [provider, wire, modelId, factory] = adapters[test.route];
	const baseUrl = `${peer}/${id}${test.route === "anthropic" ? "" : "/v1"}`;
	const model = {
		id: modelId, name: modelId, provider, api: wire, baseUrl, reasoning: false, input: ["text", "image"], cost,
		contextWindow: test.window ?? 10000, maxTokens: test.modelMax ?? 8000,
		compat: test.route === "chat" ? { supportsStore: false, maxTokensField: "max_tokens", supportsDeveloperRole: false } : {},
	};
	const transcript = normalizeContext(history);
	const estimate = api.estimateContextTokens(transcript);
	const cap = clampMaxTokensToContext(model, transcript, test.maxTokens ?? model.maxTokens);
	const models = root.createModels();
	models.setProvider(root.createProvider({
		id: provider, models: [model], api: { [wire]: factory() },
		auth: { apiKey: { name: "synthetic", async resolve() {
			return { source: "fixture", auth: { apiKey: "synthetic-context-estimate" } };
		} } },
	}));
	const controller = new AbortController();
	const events = [], response = [], payload = [];
	const options = {
		maxTokens: test.maxTokens, signal: controller.signal, cacheRetention: "none",
		maxRetries: 0,
		onPayload(body) { payload.push(structuredClone(body)); },
		onResponse(head) { response.push(head.status); },
	};
	const stream = test.native ? models.stream(model, history, options) : models.streamSimple(model, history, options);
	for await (const event of stream) {
		events.push(event.type);
		if (feed === "cancel" && event.type === "text_delta") controller.abort();
	}
	const result = await stream.result();
	const { input, output, cacheRead, cacheWrite, cacheWrite1h, reasoning, totalTokens } = result.usage;
	return {
		result,
		row: { id, estimate, cap, events, response, payload, stop: result.stopReason, text: root.contentText(result.content),
			usage: { input, output, cacheRead, cacheWrite, cacheWrite1h: cacheWrite1h ?? null, reasoning: reasoning ?? null,
				totalTokens: totalTokens ?? null, computed: api.calculateContextTokens(result.usage) } },
	};
}

const rows = [];
for (const test of fixture.wire) {
	const history = fixtureContext(fixture, test.history);
	const { row, result } = await send(test, test.id, history, test.feed);
	rows.push(row);
	if (test.feed) {
		const next = { ...history, messages: [...history.messages,
			{ ...result, timestamp: 450 }, fixtureMessage(fixture, "tail")] };
		rows.push((await send(test, `${test.id}-next`, next)).row);
	}
}
const exports = Object.keys(api).sort();
console.log(JSON.stringify({ exports, rootReexports: exports.filter((name) => Object.hasOwn(root, name)),
	utility, rows }));
