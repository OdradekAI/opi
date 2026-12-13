import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { registerHooks } from "node:module";
import { basename, dirname, join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { pathToFileURL } from "node:url";

import { exerciseRadiusOAuth } from "./radius_lazy_cases.mjs";

const [snapshot, peer] = process.argv.slice(2);
const endpoint = new URL(peer);
if (endpoint.protocol !== "http:" || endpoint.hostname !== "127.0.0.1" || peer !== endpoint.origin) {
	throw new Error("Expected an uncredentialed loopback HTTP origin");
}
if (basename(snapshot) !== "pi-1.6.1") throw new Error("Expected Pi AI 1.6.1");
const ai = join(dirname(snapshot), "node_modules", "@earendil-works", "pi-ai");
const manifest = JSON.parse(await readFile(join(ai, "package.json"), "utf8"));
assert.equal(manifest.version, "1.6.1");
function published(name, family) {
	const specifier = family
		? manifest.exports[`./${family}/*`].import.replace("*", name)
		: manifest.exports[name].import;
	return import(pathToFileURL(join(ai, specifier)).href);
}

const fetch = globalThis.fetch;
globalThis.fetch = (input, init) => {
	const url = new URL(typeof input === "string" || input instanceof URL ? input : input.url);
	assert.equal(url.origin, peer, "fixture OAuth may contact only the controlled peer");
	return fetch(input, { ...init, redirect: "error" });
};
process.env.AWS_MAX_ATTEMPTS = "1";
process.env.AWS_RETRY_MODE = "standard";
process.env.AWS_EC2_METADATA_DISABLED = "true";
const awsEnv = {
	AWS_REGION: "us-west-2", AWS_BEDROCK_FORCE_HTTP1: "1", AWS_ACCESS_KEY_ID: "FIXTURESCOPEDKEY",
	AWS_SECRET_ACCESS_KEY: "fixture-scoped-secret", AWS_SESSION_TOKEN: "fixture-scoped-session",
};

const heavy = new Set(["@anthropic-ai/sdk", "openai", "@google/genai", "@aws-sdk/client-bedrock-runtime"]);
const sdkImports = new Set();
const oauthFlows = new Set(["anthropic", "openai-codex", "openai-chatgpt", "github-copilot",
	"openrouter", "kimi-coding", "meta", "xai", "radius"]);
const oauthLoads = [];
let bedrockLoads = 0;
let rejectMeta = false;
let resolutionFailures = 0;
const hooks = registerHooks({
	resolve(specifier, context, next) {
		if (heavy.has(specifier)) sdkImports.add(specifier);
		if (rejectMeta && specifier === "./auth/oauth/meta.js" && context.parentURL?.endsWith("/dist/lazy-oauth.js")) {
			resolutionFailures++;
			throw new Error("fixture ESM resolution rejected");
		}
		return next(specifier, context);
	},
	load(url, context, next) {
		if (url.endsWith("/dist/api/bedrock-converse-stream.js")) bedrockLoads++;
		const flow = url.match(/\/dist\/auth\/oauth\/([^/]+)\.js$/)?.[1];
		if (oauthFlows.has(flow)) oauthLoads.push(flow);
		return next(url, context);
	},
});
const watchdog = setTimeout(() => { throw new Error("Registration observation did not finish"); }, 24_000);
const { createModels, createProvider, InMemoryCredentialStore } = await published(".");
const { builtinModels } = await published("all", "providers");
const { registerLazyBedrockProvider } = await published("./lazy-bedrock-provider");
const { registerLazyOAuthFlows } = await published("./lazy-oauth");
const { bedrockConverseStreamApi, setBedrockProviderLoader } = await published("bedrock-converse-stream.lazy", "api");
const { radiusProvider } = await published("radius", "providers");
const { metaProvider } = await published("meta", "providers");

const imports = () => ({ sdks: [...sdkImports].sort(), bedrock: bedrockLoads, oauth: [...oauthLoads] });
const empty = { sdks: [], bedrock: 0, oauth: [] };
const credentials = new InMemoryCredentialStore();
const models = createModels({
	credentials, authContext: { async env() { return undefined; }, async fileExists() { return false; } },
});
const radius = "lazy-radius";
const model = {
	id: "fixture.model-1", name: "fixture.model-1", provider: "bedrock", baseUrl: peer,
	api: "bedrock-converse-stream", input: ["text"], reasoning: false,
	cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 }, contextWindow: 200_000, maxTokens: 8192,
};
const context = { messages: [{ role: "user", content: "say hello", timestamp: 0 }] };
const api = bedrockConverseStreamApi();
let authCalls = 0;
models.setProvider(createProvider({
	id: model.provider, api, models: [model],
	auth: { apiKey: { name: "Fixture SigV4", async resolve() { authCalls++; return { auth: {}, env: awsEnv }; } } },
}));
models.setProvider(radiusProvider({ id: radius, name: "Fixture Radius", gateway: `${peer}/tenant/` }));
builtinModels().getModels();
const beforeRegistration = imports();
registerLazyBedrockProvider();
registerLazyOAuthFlows();
assert.equal(models.getModels().length, 1);
assert.equal(models.getProviders().find((provider) => provider.id === radius).auth.oauth.name, "Fixture Radius");
assert.equal(await models.checkAuth(radius), undefined);
assert.equal(await models.getAuth(radius), undefined);
assert.equal(authCalls, 0);
const afterRegistration = imports();
assert.deepEqual(beforeRegistration, empty);
assert.deepEqual(afterRegistration, empty);

const canary = "fixture-sensitive-error-detail";
async function drain(stream) {
	const events = [];
	for await (const event of stream) events.push(event.type);
	const result = await stream.result();
	return { events, stop: result.stopReason, text: result.content
		.filter((part) => part.type === "text").map((part) => part.text).join(""),
		body_detail: result.errorMessage?.includes(canary) ?? false };
}

// A wrapper created before registration observes the current Bedrock loader.
const held = Promise.withResolvers();
let loaderCalls = 0;
setBedrockProviderLoader(async () => {
	if (++loaderCalls === 1) throw new Error("fixture Bedrock loader rejected");
	return held.promise;
});
const rejected = api.stream(model, context);
assert.equal((await rejected.result()).errorMessage, "fixture Bedrock loader rejected");
assert.deepEqual((await drain(rejected)).events, ["error"]);
const cancelledLoader = new AbortController();
let settled = false;
const waiting = drain(api.streamSimple(model, context, { signal: cancelledLoader.signal }))
	.then((result) => { settled = true; return result; });
cancelledLoader.abort();
await new Promise(setImmediate);
assert.equal(settled, false);
held.reject(new Error("fixture Bedrock loader released"));
assert.deepEqual(await waiting, { events: ["error"], stop: "aborted", text: "", body_detail: false });
assert.equal(loaderCalls, 2);
assert.deepEqual(imports(), empty);
registerLazyBedrockProvider();

async function reached(label) {
	for (;;) {
		const response = await fetch(`${peer}/fixture/reached/${label}`, { redirect: "error" });
		if (response.status === 204) return;
		assert.equal(response.status, 404);
		await delay(10);
	}
}

const bedrock = [];
for (const scenario of ["pre-cancel", "first-503", "recover", "cancel-in-flight", "reuse", "direct"]) {
	const cancel = new AbortController();
	if (scenario === "pre-cancel") cancel.abort();
	const statuses = [];
	const options = {
		signal: cancel.signal, cacheRetention: "none", maxTokens: 256, env: awsEnv,
		headers: { "x-fixture-case": scenario },
		onResponse({ status }) { statuses.push(status); },
	};
	const stream = scenario === "direct" ? api.stream(model, context, options)
		: scenario === "reuse" ? models.stream(model, context, options) : models.streamSimple(model, context, options);
	if (scenario === "cancel-in-flight") {
		await reached("bedrock");
		cancel.abort();
	}
	bedrock.push({ case: scenario, ...(await drain(stream)), statuses });
	assert.deepEqual(imports(), scenario === "pre-cancel" ? empty :
		{ sdks: ["@aws-sdk/client-bedrock-runtime"], bedrock: 1, oauth: [] });
}
assert.equal(authCalls, 4, "only managed, admitted calls run the resolver");

const oauth = await exerciseRadiusOAuth(models, credentials, radius, reached, (scenario) => {
	assert.deepEqual(oauthLoads, scenario === "pre-cancel" ? [] : ["radius"]);
});

// Reject a literal import resolution, then remove the injected fault.
// An existing OAuth wrapper retains its rejected promise; a new one loads.
await credentials.modify("meta", async () => ({
	type: "oauth", access: "fixture-meta", refresh: "unused", expires: Date.now() + 3_600_000,
}));
models.setProvider(metaProvider());
rejectMeta = true;
const isLoadFailure = (error) => error.code === "oauth" && error.cause?.message === "fixture ESM resolution rejected";
await assert.rejects(models.getAuth("meta"), isLoadFailure);
rejectMeta = false;
registerLazyOAuthFlows();
await assert.rejects(models.getAuth("meta"), isLoadFailure);
assert.equal(resolutionFailures, 1);
assert.deepEqual(oauthLoads, ["radius"]);
models.setProvider(metaProvider());
assert.equal((await models.getAuth("meta"))?.auth.apiKey === "fixture-meta", true);
assert.deepEqual(imports(), { sdks: ["@aws-sdk/client-bedrock-runtime"], bedrock: 1, oauth: ["radius", "meta"] });

hooks.deregister();
clearTimeout(watchdog);
console.log(JSON.stringify({
	bedrock, oauth, imports: { beforeRegistration, afterRegistration, final: imports() },
	loader: { bedrockCalls: loaderCalls, bedrockPendingAfterAbort: true, bedrockAfterRelease: "aborted",
		oauthResolutionFailures: resolutionFailures, oauthSameWrapper: "error", oauthFreshWrapper: "ok" },
}));
