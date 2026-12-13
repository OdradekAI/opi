// Observe the exact ESM exports and their consumer-visible effects.
import assert from "node:assert/strict";
import { getEventListeners } from "node:events";
import { readFile } from "node:fs/promises";
import { dirname, join } from "node:path";
import { pathToFileURL } from "node:url";

const [snapshot, fixture, peer] = process.argv.slice(2);
const { cases } = JSON.parse(await readFile(fixture, "utf8"));
const install = pathToFileURL(join(dirname(snapshot), "package.json")).href;
const load = (entry = "") => import(import.meta.resolve("@earendil-works/pi-ai" + entry, install));
const entries = ["compat", "utils/identity", "utils/oauth-page", "utils/openrouter-finish-reason",
	"utils/sanitize-unicode", "utils/sleep", "utils/version"];
const modules = new Map(await Promise.all(entries.map(async (entry) => [entry, await load("/" + entry)])));
const root = await load();
const compat = modules.get("compat");
const identity = modules.get("utils/identity");
const finish = modules.get("utils/openrouter-finish-reason");
const { sanitizeSurrogates } = modules.get("utils/sanitize-unicode");
const { sleep } = modules.get("utils/sleep");
const { PI_AI_VERSION: version } = modules.get("utils/version");
const { oauthSuccessHtml, oauthErrorHtml } = modules.get("utils/oauth-page");
const { builtinModels } = await load("/providers/all");
const { openAICompletionsApi } = await load("/api/openai-completions.lazy");
const manifest = JSON.parse(await readFile(join(dirname(snapshot), "node_modules/@earendil-works/pi-ai/package.json"), "utf8"));
assert.equal(version, manifest.version);
assert.equal(version, "1.6.1");
const origin = new URL(peer);
assert.equal(origin.protocol, "http:");
assert.equal(origin.hostname, "127.0.0.1");
assert.equal(origin.origin, peer);
const realFetch = globalThis.fetch;
globalThis.fetch = (input, init) => {
	const url = new URL(input instanceof Request ? input.url : input);
	assert.equal(url.origin, peer);
	assert.equal(url.username, "");
	assert.equal(url.password, "");
	return realFetch(input, { ...init, redirect: "error" });
};
const env = Object.fromEntries(["OPENAI", "OPENROUTER", "NVIDIA", "OPENCODE", "ANTHROPIC", "GEMINI"]
	.map((id) => [id + "_API_KEY", "synthetic-ambient"]));

async function observe(spec) {
	const order = [];
	const events = [];
	const provider = spec.provider ?? "openrouter";
	const model = {
		id: spec.model ?? "gpt-4o-mini", name: "Fixture chat", api: spec.wire ?? "openai-completions", provider,
		baseUrl: peer + "/" + spec.id + "/v1", input: ["text"], reasoning: false, contextWindow: 128000,
		maxTokens: 4096, cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
		headers: Object.fromEntries(spec.modelHeaders ?? []),
		compat: spec.wire === "openai-responses" ? { supportsMidConvoSystemMessages: false } :
			{ supportsStore: false, supportsDeveloperRole: false, maxTokensField: "max_tokens" },
	};
	const content = spec.units ? String.fromCharCode(...spec.units) : "entry probe";
	const context = { messages: [{ role: "user", content, timestamp: 0 }] };
	const options = {
		env, maxTokens: 256, cacheRetention: "none", sessionId: spec.sessionId,
		headers: Object.fromEntries(spec.callHeaders ?? []), identity: spec.callIdentity,
		apiKey: spec.auth === "explicit" ? "synthetic-explicit" : undefined,
		onPayload: () => { order.push("payload"); },
		onResponse: () => { order.push("response"); },
		onProviderStreamEvent: () => { order.push("raw"); },
	};
	let stream;
	switch (spec.entry) {
		case "compatSimple": stream = compat.streamSimple(model, context, options); break;
		case "compatNative": stream = compat.stream(model, context, options); break;
		case "alias": stream = compat.streamOpenAICompletions(model, root.normalizeContext(context), options); break;
		default: {
			const models = builtinModels({ authContext: {
				env: async (name) => env[name], fileExists: async () => false,
			} });
			const driver = spec.identity ? identity.withClientIdentity(models, spec.identity) : models;
			stream = driver.streamSimple(model, context, options);
		}
	}
	for await (const event of stream) events.push(event.type.replace(/^toolcall_/, "tool_call_"));
	const result = await stream.result();
	return {
		id: spec.id, events, order, result: {
			stop: result.stopReason === "toolUse" ? "tool_use" : result.stopReason,
			responseId: result.responseId ?? null, rawStop: result.rawStopReason ?? null,
			error: result.errorMessage ?? null,
			retry: result.stopReason === "error" ? root.isRetryableAssistantError(result) ? "transient" : "terminal" : "valid",
			text: result.content.filter((block) => block.type === "text").map((block) => block.text).join(""),
			reasoning: result.content.filter((block) => block.type === "thinking").map((block) => block.thinking).join(""),
			tools: result.content.filter((block) => block.type === "toolCall").map((block) =>
				({ id: block.id, name: block.name, args: block.arguments })),
		},
	};
}

async function observeSleep() {
	const signal = new AbortController();
	await sleep(2, signal.signal);
	assert.equal(getEventListeners(signal.signal, "abort").length, 0);
	const reason = { marker: "fixture cancel reason" };
	signal.abort(reason);
	const preCancelled = await sleep(60_000, signal.signal).then(() => false, (error) => error === reason);
	const during = new AbortController();
	const waiting = sleep(60_000, during.signal);
	assert.equal(getEventListeners(during.signal, "abort").length, 1);
	during.abort(reason);
	const midCancelled = await waiting.then(() => false, (error) => error === reason);
	assert.equal(getEventListeners(during.signal, "abort").length, 0);
	return { completed: true, preCancelled, midCancelled };
}

function observeFinish() {
	const raw = { stopReason: "error", errorMessage: "fixture prefix", rawStopReason: "error", content: [] };
	const read = [undefined, "", 21, "STOP"].map((native_finish_reason) =>
		finish.readOpenRouterNativeFinishReason({ native_finish_reason }) ?? null);
	finish.applyOpenRouterNativeFinishReason(raw, "error", "OTHER");
	const hidden = { stopReason: "stop", content: [{ type: "thinking", thinking: "hidden" }] };
	finish.flagOpenRouterEmptyStop(hidden, "OTHER");
	assert.deepEqual(read, [null, null, null, "STOP"]);
	assert.equal(raw.rawStopReason, "error.OTHER");
	assert.equal(raw.errorMessage, "fixture prefix (native_finish_reason: OTHER)");
	assert.equal(hidden.stopReason, "error");
	return { read, raw, hidden };
}

function observeIdentity() {
	const app = { name: "fixture", url: "https://example.invalid/fixture", categories: ["cli-agent", "test"] };
	const defaults = { userAgent: "short", attribution: app, version: "custom-version" };
	const combined = identity.mergeClientIdentity(undefined, defaults, { attribution: null, version: undefined });
	assert.deepEqual(combined, { userAgent: "short", attribution: null, version: "custom-version" });
	assert.equal(identity.formatUserAgent(combined), "pi");
	assert.equal(identity.getClientVersion(combined), "custom-version");
	assert.deepEqual(identity.getIdentityHeaders({ provider: "openrouter", baseUrl: peer }, combined),
		{ "User-Agent": "pi" });
	const targets = Object.fromEntries(Object.entries({
		openrouter: "https://openrouter.ai/api/v1", nvidia: "https://integrate.api.nvidia.com/v1",
		opencode: "https://opencode.ai/zen/v1", generic: "https://example.invalid/v1",
	}).map(([id, baseUrl]) => [id, identity.getAttributionHeaders({ provider: "alias", baseUrl }, defaults)]));
	assert.deepEqual(identity.getOpenCodeSessionHeaders({ provider: "alias", baseUrl: "https://opencode.ai/" }, "session"),
		{ "x-opencode-session": "session" });
	const view = identity.withClientIdentity(root.createModels(), defaults);
	assert.equal(typeof view.setProvider, "function");
	assert.equal(view.getProvider("entry-view"), undefined);
	view.setProvider(root.createProvider({
		id: "entry-view", models: [], api: { "openai-completions": openAICompletionsApi() },
	}));
	assert.equal(view.getProvider("entry-view").id, "entry-view");
	view.deleteProvider("entry-view");
	assert.equal(view.getProvider("entry-view"), undefined);
	const pathLookalike = identity.getAttributionHeaders(
		{ provider: "alias", baseUrl: "https://example.invalid/openrouter.ai" }, defaults,
	);
	return { defaultUserAgent: identity.formatUserAgent(), combined, targets,
		attribution: identity.PI_ATTRIBUTION, pathLookalike };
}

async function observeCompatRegistry() {
	const api = "entry exact V1";
	const model = { ...compat.getModel("openai", "gpt-4o-mini"), api, provider: "entry-extension" };
	const baseline = compat.getApiProviders().map((entry) => entry.api).sort();
	const dispatches = [];
	function adapter(label, mode) {
		return () => {
			dispatches.push([label, mode]);
			const stream = root.createAssistantMessageEventStream();
			const message = { role: "assistant", provider: model.provider, api, model: model.id,
				content: [{ type: "text", text: label }], timestamp: 0, stopReason: "stop", usage: {
					input: 0, output: 0, cacheRead: 0, cacheWrite: 0, totalTokens: 0,
					cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
				} };
			stream.push({ type: "done", reason: "stop", message });
			stream.end();
			return stream;
		};
	}
	for (const label of ["first", "second"]) {
		compat.registerApiProvider({ api, stream: adapter(label, "native"), streamSimple: adapter(label, "simple") }, label);
		if (label === "first") await compat.complete(model, { messages: [] });
	}
	compat.unregisterApiProviders("first");
	compat.registerBuiltInApiProviders();
	assert.equal(compat.getApiProviders().filter((entry) => entry.api === api).length, 1);
	assert.equal(compat.getApiProvider(api.toLowerCase()), undefined);
	await compat.completeSimple(model, { messages: [] });
	assert.throws(() => compat.getApiProvider(api).stream({ ...model, api: "other" }, { messages: [] }), /Mismatched api/);
	compat.unregisterApiProviders("second");
	assert.throws(() => compat.stream(model, { messages: [] }), /No API provider registered/);
	assert.throws(() => compat.streamSimple(model, { messages: [] }), /No API provider registered/);
	await assert.rejects(compat.complete(model, { messages: [] }), /No API provider registered/);
	await assert.rejects(compat.completeSimple(model, { messages: [] }), /No API provider registered/);
	compat.resetApiProviders();
	assert.deepEqual(compat.getApiProviders().map((entry) => entry.api).sort(), baseline);
	assert.deepEqual(dispatches, [["first", "native"], ["second", "simple"]]);
	return { baseline, dispatches, removed: true, exactMatch: true,
		missingStream: "sync throw", missingComplete: "promise rejection" };
}

const rows = [];
for (const spec of cases) rows.push(await observe(spec));
const inventory = {
	providers: [...compat.getProviders()].sort(), exampleCount: compat.getModels("openai").length,
	exampleApi: compat.getModel("openai", "gpt-4o-mini").api,
	missing: compat.getModel("openai", "entry-missing") === undefined,
};
const pages = {
	success: oauthSuccessHtml("登录 <complete> & 'quoted' \"text\""),
	error: oauthErrorHtml("登录 <failed> & 'quoted' \"text\"", "detail <sample>\nnext line"),
	emptyDetails: oauthErrorHtml("no details", ""),
};
console.log(JSON.stringify({
	rows, inventory, version, pages, sleep: await observeSleep(), finish: observeFinish(), identity: observeIdentity(),
	compatRegistry: await observeCompatRegistry(),
	unicode: Object.fromEntries(cases.filter(({ units }) => units)
		.map(({ id, units }) => [id, sanitizeSurrogates(String.fromCharCode(...units))])),
	exports: Object.fromEntries([...modules].map(([name, value]) => [name, Object.keys(value).sort()])),
	rootExports: Object.keys(root).sort(),
}));
