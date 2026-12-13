import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { dirname, join } from "node:path";
import { pathToFileURL } from "node:url";

const [snapshot, input, calls, peer] = process.argv.slice(2);
const origin = new URL(peer);
assert.equal(origin.protocol, "http:");
assert.equal(origin.hostname, "127.0.0.1");
assert.equal(origin.origin, peer);
const install = pathToFileURL(join(dirname(snapshot), "package.json")).href;
const load = (suffix = "") => import(import.meta.resolve("@earendil-works/pi-ai" + suffix, install));
const [root, helpers, { githubCopilotProvider }] = await Promise.all([
	load(), load("/api/github-copilot-headers"), load("/providers/github-copilot"),
]);
const fixture = JSON.parse(await readFile(input, "utf8"));
const cases = JSON.parse(await readFile(calls, "utf8"));
const adapters = Object.fromEntries(await Promise.all(Object.keys(fixture.models)
	.map(async (api) => [api, await load("/api/" + api)])));
const provider = "github-copilot";
const token = "synthetic-copilot-env";
const access = "tid=synthetic-headers;proxy-ep=proxy.copilot-fixture.invalid;";
const cost = { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 };

function messages(history, api, model) {
	return fixture.histories[history].map((name, i) => {
		const { add, ...message } = structuredClone(fixture.messages[name]);
		message.timestamp = i + 1;
		if (add) message.toolsAdded = add.map((key) => fixture.tools[key]);
		if (message.role === "assistant") Object.assign(message, {
			api, provider, model, usage: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, totalTokens: 0, cost },
		});
		if (message.role === "toolResult") message.isError ??= false;
		return message;
	});
}

const pure = Object.fromEntries(Object.keys(fixture.histories).map((key) => {
	const history = messages(key, "openai-completions", fixture.models["openai-completions"]);
	return [key, {
		initiator: helpers.inferCopilotInitiator(history), vision: helpers.hasCopilotVisionInput(history),
		withVision: Object.entries(helpers.buildCopilotDynamicHeaders({ messages: history, hasImages: true })),
		withoutVision: Object.entries(helpers.buildCopilotDynamicHeaders({ messages: history, hasImages: false })),
	}];
}));

async function observe(spec) {
	const { id, api } = spec;
	const name = fixture.models[api];
	const credentials = new root.InMemoryCredentialStore();
	if (spec.auth === "oauth") await credentials.modify(provider, async () => ({
		type: "oauth", access, refresh: "synthetic-copilot-refresh", expires: Date.now() + 3_600_000,
	}));
	const envReads = [];
	const env = spec.auth === "missing" ? {} : { COPILOT_GITHUB_TOKEN: token };
	const models = root.createModels({ credentials, authContext: {
		async env(key) { envReads.push(key); return env[key]; }, async fileExists() { return false; },
	}, ...(spec.identity ? { identity: { userAgent: { custom: "fixture-collection/1" } } } : {}) });
	const factory = githubCopilotProvider();
	models.setProvider(factory);
	const published = models.getModel(provider, name);
	assert.equal(published?.api, api);
	assert.deepEqual(envReads, [], "factory and offline lookup must not resolve authentication");
	const model = { ...published, baseUrl: `${peer}/${id}` };
	if (spec.native !== undefined) model.compat = { ...model.compat, supportsMidConvoSystemMessages: spec.native };
	if (spec.noImages) model.input = ["text"];
	if (spec.dropStatic) delete model.headers;
	if (spec.modelHeaders || spec.transform === "ordinary") {
		model.headers = { ...model.headers, ...spec.modelHeaders,
			...(spec.transform === "ordinary" ? { "x-flavor": "model", "x-remove": "model" } : {}) };
	}
	const trace = [];
	const destinations = [];
	const abort = new AbortController();
	const options = {
		maxTokens: 96, maxRetries: 0, cacheRetention: spec.session ?? "none", headers: spec.headers,
		...(spec.session ? { sessionId: "fixture-session" } : {}),
		...(spec.identity ? { identity: { userAgent: { custom: "fixture-call/2" } } } : {}),
		signal: AbortSignal.any([abort.signal, AbortSignal.timeout(8000)]),
		onPayload(body) { trace.push(["payload", structuredClone(body)]); },
		onResponse(head) {
			trace.push(["response", head.status]);
			if (spec.cancel === "response") abort.abort();
		},
		fetch(input, init) {
			const url = new URL(input instanceof Request ? input.url : input);
			destinations.push(url.origin);
			if (spec.auth === "oauth") {
				assert.equal(url.origin, "https://api.copilot-fixture.invalid");
				return globalThis.fetch(`${peer}/${id}/account${url.pathname}${url.search}`, { ...init, redirect: "error" });
			}
			assert.equal(url.origin, peer);
			assert.ok(url.pathname.startsWith(`/${id}/`));
			return globalThis.fetch(input, { ...init, redirect: "error" });
		},
	};
	if (spec.transform) options.transformHeaders = (headers) => {
		trace.push(["transform", Object.entries(headers)]);
		if (spec.transform === "managed") return { ...headers, "Openai-Intent": "transform-intent" };
		if (spec.transform === "assembled") return { ...headers, "Openai-Intent": null, "Copilot-Vision-Request": "true" };
		return { ...headers, "x-transform": "callback" };
	};
	if (spec.cancel === "before") abort.abort();
	const context = { messages: messages(spec.history, api, name) };
	const stream = spec.direct
		? adapters[api].streamSimple(model, context, { ...options, apiKey: token })
		: models.streamSimple(model, context, options);
	for await (const event of stream) trace.push(["event", event.type]);
	const result = await stream.result();
	return {
		id, trace, stop: result.stopReason, text: root.contentText(result.content),
		error: result.errorMessage ?? null, saved: Boolean(await credentials.read(provider)),
		provider: result.provider, model: result.model, usage: [result.usage.input, result.usage.output],
		catalogBase: published.baseUrl ?? factory.baseUrl, catalogHeaders: Object.entries(published.headers ?? {}),
		destinations,
	};
}

const rows = [];
for (const spec of cases) rows.push(await observe(spec));
console.log(JSON.stringify({
	exports: Object.keys(helpers).sort(), rootExports: Object.keys(helpers).filter((name) => name in root).sort(),
	pure, rows,
}));
