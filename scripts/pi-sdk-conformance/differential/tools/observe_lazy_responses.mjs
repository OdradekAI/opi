import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { registerHooks } from "node:module";
import { basename, dirname, join } from "node:path";
import { pathToFileURL } from "node:url";

const [snapshot, peer] = process.argv.slice(2);
const endpoint = new URL(peer);
if (endpoint.protocol !== "http:" || endpoint.hostname !== "127.0.0.1" || peer !== endpoint.origin) {
	throw new Error("Expected an uncredentialed loopback HTTP origin");
}
if (basename(snapshot) !== "pi-1.6.1") throw new Error("Expected Pi AI 1.6.1");
const packages = join(dirname(snapshot), "node_modules", "@earendil-works");
const ai = join(packages, "pi-ai");
const manifest = JSON.parse(await readFile(join(ai, "package.json"), "utf8"));
assert.equal(manifest.version, "1.6.1");
const fromAI = (entry, fallback) => import(pathToFileURL(join(ai, manifest.exports[entry]?.import ?? fallback)).href);

const heavy = new Set(["@anthropic-ai/sdk", "openai", "@google/genai", "@aws-sdk/client-bedrock-runtime"]);
const sdkImports = new Set();
let responseLoads = 0;
const hook = registerHooks({
	resolve(specifier, context, next) {
		if (heavy.has(specifier)) sdkImports.add(specifier);
		return next(specifier, context);
	},
	load(url, context, next) {
		if (url.endsWith("/dist/api/openai-responses.js")) responseLoads++;
		return next(url, context);
	},
});
const watchdog = setTimeout(() => { throw new Error("Lazy Responses observation did not finish"); }, 16_000);
const { createModels, createProvider } = await fromAI(".");
await fromAI("./compat");
const { builtinModels } = await fromAI("./providers/all", "./dist/providers/all.js");
builtinModels().getModels();
const { lazyApi } = await fromAI("./api/lazy", "./dist/api/lazy.js");
const { openAIResponsesApi } = await fromAI("./api/openai-responses.lazy", "./dist/api/openai-responses.lazy.js");
const { InMemoryTelemetryContext } = await import(
	pathToFileURL(join(packages, "pi-telemetry", "dist", "index.js")).href,
);
const token = "local-provider-key";
const model = {
	id: "gpt-4o", name: "gpt-4o", provider: "lazy-responses", baseUrl: `${peer}/v1`,
	api: "openai-responses", input: ["text"], reasoning: true, thinkingLevelMap: { medium: null },
	cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 }, contextWindow: 200_000, maxTokens: 8192,
};
const context = { messages: [{ role: "user", content: "say hello", timestamp: 0 }] };
const api = openAIResponsesApi();
const models = createModels({
	credentials: { async read() { return undefined; } },
	authContext: { async env() { return undefined; }, async fileExists() { return false; } },
});
const pendingAuth = Promise.withResolvers();
const releaseAuth = Promise.withResolvers();
let authCalls = 0;
models.setProvider(createProvider({
	id: model.provider, api, models: [model],
	auth: { apiKey: {
		name: "Fixture API key",
		async resolve() {
			authCalls++;
			if (authCalls === 1) return undefined;
			if (authCalls === 2) {
				pendingAuth.resolve();
				await releaseAuth.promise;
			}
			return { auth: { apiKey: token } };
		},
	} },
}));
assert.equal(models.getModels().length, 1);
const imports = () => ({ sdks: [...sdkImports].sort(), responses: responseLoads });
const afterRegistration = imports();
assert.deepEqual(afterRegistration, { sdks: [], responses: 0 });
assert.equal(authCalls, 0);

let loadCalls = 0;
const held = Promise.withResolvers();
const loader = lazyApi(async () => {
	loadCalls++;
	if (loadCalls === 1) throw new Error("fixture loader unavailable");
	if (loadCalls === 2) await held.promise;
	return api;
});
assert.equal(loadCalls, 0);
const failed = loader.stream(model, context);
assert.equal((await failed.result()).errorMessage, "fixture loader unavailable");
const loadCancel = new AbortController();
let cancelledBeforeRelease = false;
const cancelledLoad = loader.stream(model, context, { signal: loadCancel.signal }).result()
	.then((message) => { cancelledBeforeRelease = true; return message; });
loadCancel.abort();
await new Promise(setImmediate);
assert.equal(cancelledBeforeRelease, false);
held.reject(new Error("fixture loader stopped"));
assert.equal((await cancelledLoad).stopReason, "aborted");
assert.deepEqual(imports(), afterRegistration);

const cases = [];
const checkpoints = [];
for (const [index, test] of [
	"pre-cancel", "missing-auth", "cancel-auth", "first-http-failure", "recover", "reuse", "direct",
].entries()) {
	const direct = test === "direct";
	const memory = direct ? undefined : new InMemoryTelemetryContext();
	const cancel = new AbortController();
	if (test === "pre-cancel") cancel.abort();
	const response = Promise.withResolvers();
	const hooks = [];
	const options = {
		signal: cancel.signal, maxTokens: 256, maxRetries: 0, timeoutMs: 8000,
		cacheRetention: "none", sessionId: "disabled-cache-session", headers: { "x-fixture-case": test },
		telemetry: memory, reasoning: "medium",
		onPayload() { hooks.push(["payload"]); },
		onResponse({ status }) { hooks.push(["response", status]); response.resolve(); },
		fetch(input, init) {
			const url = new URL(typeof input === "string" || input instanceof URL ? input : input.url);
			assert.equal(url.href, `${peer}/v1/responses`, "only the fixture may receive model requests");
			return globalThis.fetch(input, { ...init, redirect: "error" });
		},
	};
	const before = authCalls;
	const stream = direct
		? loader.stream(model, context, { ...options, apiKey: token, reasoningEffort: "high" })
		: models.streamSimple(model, context, options);
	const spans = memory?.getSpans() ?? [];
	assert.ok(spans.every((span) => !span.settled));
	if (test === "cancel-auth") {
		await pendingAuth.promise;
		cancel.abort();
	}
	if (index >= 3) await response.promise;
	const events = [];
	for await (const event of stream) events.push(event.type);
	const result = await stream.result();
	if (test === "cancel-auth") releaseAuth.resolve();
	await new Promise(setImmediate);
	cases.push({
		case: test, auth_calls: authCalls - before, before_iteration: index >= 3, hooks, events,
		stop: result.stopReason, text: result.content.filter((part) => part.type === "text").map((part) => part.text).join(""),
		reasoning: spans[0]?.attributes.reasoning ?? null, spans: spans.length,
		settled: memory?.getSpans().filter((span) => span.settled).length ?? 0,
	});
	checkpoints.push(imports());
}
assert.deepEqual(checkpoints.slice(0, 3), Array(3).fill(afterRegistration));
assert.deepEqual(checkpoints.slice(3), Array(4).fill({ sdks: ["openai"], responses: 1 }));
assert.equal(loadCalls, 3);
hook.deregister();
clearTimeout(watchdog);
console.log(JSON.stringify({
	cases, imports: { afterRegistration, checkpoints },
	loader: { calls: loadCalls, failure: "error", pendingAfterAbort: true, afterRelease: "aborted", recovery: "stop" },
}));
