// Run published factory instances and use the loopback proxy without rewriting model URLs.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { pathToFileURL } from "node:url";

const [install, casesPath] = process.argv.slice(2);
const packageUrl = pathToFileURL(resolve(install, "package.json")).href;
const load = (entry) => import(import.meta.resolve(
	"@earendil-works/pi-ai" + (entry ? "/" + entry : ""), packageUrl,
));
const [all, { createModels, getModelType }, { InMemoryCredentialStore }] = await Promise.all([
	load("providers/all"), load("models"), load(""),
]);

const aggregate = all.builtinModels();
const providers = all.builtinProviders();
const ids = providers.map((provider) => provider.id).sort();
assert.deepEqual(ids, all.getBuiltinProviders().sort());
assert.deepEqual(ids, aggregate.getProviders().map((provider) => provider.id).sort());
const factories = new Map();
const inventory = [];
for (const builtin of providers) {
	const exports = await load("providers/" + builtin.id);
	const candidates = Object.entries(exports).filter(([key, value]) =>
		key.endsWith("Provider") && typeof value === "function",
	);
	assert.equal(candidates.length, 1, builtin.id);
	const [[symbol, factory]] = candidates;
	const provider = factory();
	factories.set(provider.id, factory);
	assert.equal(provider.id, builtin.id);
	assert.equal(provider.name, builtin.name);
	assert.equal(provider.baseUrl, aggregate.getProvider(provider.id).baseUrl);
	const models = provider.getAllModels?.() ?? provider.getModels();
	assert.deepEqual(models, aggregate.getAllModels(provider.id));
	const groups = Object.groupBy(models, (model) =>
		JSON.stringify([getModelType(model), model.api, model.baseUrl]),
	);
	const routes = Object.entries(groups).map(([key, group]) => {
		const [operation, api, baseUrl] = JSON.parse(key);
		const preferred = provider.id === "google" && group.find((model) => model.id === "gemini-2.5-flash");
		const model = preferred || group.find((model) => !model.reasoning) || group[0];
		return { operation, api, baseUrl, model: model.id, count: group.length };
	});
	inventory.push({
		id: provider.id, name: provider.name, symbol, baseUrl: provider.baseUrl ?? null,
		apiKey: Boolean(provider.auth?.apiKey), oauth: Boolean(provider.auth?.oauth), routes,
	});
}
console.log("BUILTIN_INVENTORY", JSON.stringify({ providers: ids, profiles: inventory }));

if (casesPath) {
	const proxy = new URL(process.env.HTTPS_PROXY);
	assert.equal(proxy.protocol, "http:");
	assert.equal(proxy.hostname, "127.0.0.1");
	assert.equal(process.env.NODE_USE_ENV_PROXY, "1");
	const { cases, hosts } = JSON.parse(readFileSync(casesPath, "utf8"));
	const allowed = new Set(hosts);
	const originalFetch = globalThis.fetch;
	const fetch = (input, init) => {
		const url = new URL(input instanceof Request ? input.url : input);
		assert.ok(url.protocol === "https:" && allowed.has(url.hostname) && !url.username && !url.password,
			"Unexpected fixture destination " + url.origin);
		return originalFetch(input, { ...init, redirect: "error" });
	};
	globalThis.fetch = fetch;
	const rows = [];
	for (const spec of cases) {
		const envReads = [];
		const credentials = new InMemoryCredentialStore();
		if (spec.token) {
			await credentials.modify(spec.provider, async () => ({
				type: "oauth", access: spec.token, refresh: "fixture-refresh",
				expires: Date.now() + 3_600_000, accountId: "fixture-account",
			}));
		}
		const authContext = {
			async env(key) {
				envReads.push(key);
				return spec.env[key];
			},
			async fileExists() { return false; },
		};
		const models = createModels({ authContext, credentials });
		models.setProvider(factories.get(spec.provider)());
		assert.deepEqual(envReads, [], "factory should not resolve auth");
		if (spec.refresh) {
			const refreshed = await models.refresh({ providers: [spec.provider], allowNetwork: true });
			assert.equal(refreshed.errors.size, 0, spec.id);
		}
		const model = models.getModelOfType(spec.operation, spec.provider, spec.model);
		assert.ok(model, spec.id);
		if (!spec.refresh) assert.deepEqual(envReads, [], "offline lookup should not resolve auth");
		const resolved = await models.getAuth(spec.provider);
		const trace = [];
		const options = {
			env: spec.env, transport: "sse", fetch,
			...(spec.operation === "chat" ? { sessionId: "fixture-session" } : {}),
			headers: { "x-opi-builtin-case": spec.id },
			signal: AbortSignal.timeout(15_000),
			...(spec.omit_max_tokens ? {} : { maxTokens: 96 }),
			...(spec.cache_retention ? { cacheRetention: spec.cache_retention } : {}),
			onPayload: (payload) => { trace.push(["payload", structuredClone(payload)]); },
			onResponse: (response) => { trace.push(["response", response.status]); },
		};
		const prompt = "builtin route probe";
		let result;
		let content;
		switch (spec.operation) {
			case "chat":
				result = await models.completeSimple(model, {
					messages: [{ role: "user", content: prompt, timestamp: 0 }],
				}, options);
				content = { text: result.content.filter((block) => block.type === "text")
					.map((block) => block.text).join("") };
				break;
			case "classifier":
				result = await models.classify(model, { state: { note: prompt }, questions: {
					ready: { type: "bool", instructions: "Ready?", criteria: { true: "Yes.", false: "No." } },
				} }, options);
				content = { size: Object.keys(result.answers ?? {}).length };
				break;
			case "image":
				result = await models.generateImages(model, { input: [{ type: "text", text: prompt }] }, options);
				content = { size: result.output.length };
				break;
			default:
				throw new Error("Unknown operation " + spec.operation);
		}
		rows.push({
			id: spec.id, api: model.api, baseUrl: model.baseUrl,
			auth: resolved ? { configured: true, source: resolved.source ?? null } : { configured: false },
			result: {
				provider: result.provider, model: result.model, ok: result.stopReason === "stop",
				...content, error: result.errorMessage ?? null,
			},
			trace, envReads,
		});
	}
	console.log("BUILTIN_ROWS", JSON.stringify(rows));
}
