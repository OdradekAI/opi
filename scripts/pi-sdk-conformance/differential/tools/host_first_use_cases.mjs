import { InMemoryCredentialStore, createModels, createProvider } from "@earendil-works/pi-ai";
import { anthropicMessagesApi } from "@earendil-works/pi-ai/api/anthropic-messages.lazy";
import { bedrockConverseStreamApi } from "@earendil-works/pi-ai/api/bedrock-converse-stream.lazy";
import { lazyApi } from "@earendil-works/pi-ai/api/lazy";
import { anthropicProvider } from "@earendil-works/pi-ai/providers/anthropic";

const token = "fixture-anthropic-key";
const aws = {
	AWS_REGION: "us-west-2", AWS_BEDROCK_FORCE_HTTP1: "1", AWS_ACCESS_KEY_ID: "FIXTURESCOPEDKEY",
	AWS_SECRET_ACCESS_KEY: "fixture-scoped-secret", AWS_SESSION_TOKEN: "fixture-scoped-session",
	AWS_MAX_ATTEMPTS: "1", AWS_RETRY_MODE: "standard", AWS_EC2_METADATA_DISABLED: "true",
};
const emptyContext = { async env() {}, async fileExists() { return false; } };
const loads = () => [...(globalThis.opiFixtureLoads ?? [])];
const indices = (count) => Array.from({ length: count }, (_, i) => i);
const deferred = () => {
	let resolve;
	const promise = new Promise((done) => { resolve = done; });
	return { promise, resolve };
};

function modelRoute(peer, protocol) {
	const anthropic = protocol === "anthropic";
	const id = anthropic ? "claude-sonnet-4-6" : "fixture.model-1";
	return {
		id, name: id, provider: protocol, baseUrl: peer,
		api: anthropic ? "anthropic-messages" : "bedrock-converse-stream",
		input: ["text"], reasoning: false, contextWindow: 200_000, maxTokens: 8192,
		cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
	};
}

function readError(message) {
	const error = message?.errorMessage ?? "";
	if (!error) return null;
	for (const [name, pattern] of [
		["setup", /fixture setup failure/], ["callback", /fixture loader rejection/],
		["evaluation", /fixture evaluation rejected/], ["uninitialized-export", /fixture evaluation uninitialized/],
		["opaque-import", /reading 'endsWith'|invalid url/i], ["http", /503|fixture service unavailable/i],
		["aborted", /abort|cancel/i],
	]) if (pattern.test(error)) return name;
	return error;
}

async function call(model, stage, index, stream, signal = undefined) {
	const id = `${model.provider}/${stage}/${index}`;
	const trace = [];
	const options = {
		signal, maxTokens: 256, cacheRetention: "none", timeoutMs: 12_000,
		maxRetries: stage === "retry" ? 1 : 0,
		headers: { "x-fixture-case": id },
		onPayload() { trace.push("payload"); },
		onResponse({ status }) { trace.push(["response", status]); },
	};
	const context = {
		messages: [{ role: "user", content: [{ type: "text", text: `hello ${id}` }], timestamp: 0 }],
	};
	const resultStream = stream(model, context, options);
	for await (const event of resultStream) {
		trace.push(event.type === "text_delta" ? [event.type, event.delta] : event.type);
	}
	const result = await resultStream.result();
	const text = result?.content.filter((part) => part.type === "text").map((part) => part.text).join("");
	return { id, trace, stop: result?.stopReason, text, error: readError(result) };
}

async function observeRoute(peer, protocol) {
	const route = modelRoute(peer, protocol);
	const api = protocol === "anthropic" ? anthropicMessagesApi() : bedrockConverseStreamApi();
	const models = createModels({ credentials: new InMemoryCredentialStore(), authContext: emptyContext });
	let calls = 0;
	let hold;
	models.setProvider(createProvider({
		id: route.provider, api, models: [route],
		auth: { apiKey: { name: "Fixture", async resolve() {
			calls++;
			if (hold) {
				if (++hold.entered === 8) hold.ready.resolve();
				await hold.release.promise;
				throw new Error("fixture setup failure");
			}
			return protocol === "anthropic" ? { auth: { apiKey: token } } : { auth: {}, env: aws };
		} } },
	}));
	if (models.getModel(route.provider, route.id)?.id !== route.id) throw new Error("fixture registration");
	const steps = [];
	const wave = async (stage, count, signalFor = () => undefined) => {
		const rows = await Promise.all(indices(count).map((index) => call(route, stage, index,
			(model, context, options) => index % 2
				? models.stream(model, context, options) : models.streamSimple(model, context, options),
			signalFor(index))));
		steps.push({ stage, calls, loads: loads(), rows });
	};
	await wave("pre-cancel", 1, () => AbortSignal.abort());
	await wave("cold", 8);
	await wave("http-fail", 2);
	await wave("next", 2);
	if (protocol === "anthropic") await wave("retry", 2);
	const abort = new AbortController();
	hold = { entered: 0, ready: deferred(), release: deferred() };
	const failed = wave("setup-fail", 8, (index) => index === 0 ? abort.signal : undefined);
	await hold.ready.promise;
	abort.abort();
	hold.release.resolve();
	await failed;
	hold = undefined;
	await wave("setup-next", 2);
	return steps;
}

async function observeLoaders(peer) {
	const route = modelRoute(peer, "anthropic");
	const invoke = (api) => (model, context, options) =>
		api.stream(model, context, { ...options, apiKey: token });
	const wave = (api, stage, count) => Promise.all(indices(count).map(
		(index) => call(route, stage, index, invoke(api)),
	));
	const gate = deferred();
	let calls = 0;
	let reject = true;
	const callback = lazyApi(async () => {
		calls++;
		if (reject) {
			await gate.promise;
			throw new Error("fixture loader rejection");
		}
		return anthropicMessagesApi();
	});
	const pending = wave(callback, "loader-fail", 8);
	const callbacksBeforeRelease = calls;
	gate.resolve();
	const failed = await pending;
	reject = false;
	const recovered = await wave(callback, "loader-next", 2);

	let imports = 0;
	const evaluation = lazyApi(async () => {
		imports++;
		const module = await import("./host_first_use_fault.mjs");
		return module.implementation();
	});
	globalThis.opiFixtureRejectEvaluation = true;
	const first = await wave(evaluation, "eval-fail", 8);
	globalThis.opiFixtureRejectEvaluation = false;
	const same = await wave(evaluation, "eval-next", 2);

	return {
		callbacksBeforeRelease, calls, callback: [...failed, ...recovered],
		imports, evaluations: globalThis.opiFixtureEvaluations, evaluation: [...first, ...same],
	};
}

async function observeOAuth(peer, registerOAuth) {
	const credentials = new InMemoryCredentialStore();
	const models = createModels({ credentials, authContext: emptyContext });
	models.setProvider(anthropicProvider());
	await credentials.modify("anthropic", async () => ({
		type: "oauth", access: "fixture-saved-oauth", refresh: "fixture-saved-refresh",
		expires: Date.now() + 3_600_000,
	}));
	const check = await models.checkAuth("anthropic");
	const before = loads();
	const wave = async (count, expected = "fixture-saved-oauth") => {
		const rows = await Promise.all(indices(count).map(async () => {
			try {
				const auth = await models.getAuth("anthropic");
				return auth?.auth.apiKey === expected ? "ready" : "unexpected-auth";
			} catch (error) {
				const detail = error.cause?.message ?? error.message;
				if (detail.includes("fixture refresh rejected")) return "refresh-failed";
				return /reading 'endsWith'|invalid url/i.test(detail) ? "opaque-import" : detail;
			}
		}));
		return { rows, loads: loads() };
	};
	const first = await wave(8);
	registerOAuth();
	const same = await wave(2);
	models.setProvider(anthropicProvider());
	const fresh = await wave(2);
	const refresh = {};
	if (fresh.rows.every((row) => row === "ready")) {
		const fetch = globalThis.fetch;
		globalThis.fetch = async (url, init) => {
			if (url !== "https://platform.claude.com/v1/oauth/token") throw new Error(`unexpected OAuth URL ${url}`);
			const response = await fetch(`${peer}/v1/oauth/token`, { ...init, redirect: "manual" });
			if (response.status >= 300 && response.status < 400) throw new Error("unexpected OAuth redirect");
			return response;
		};
		try {
			for (const phase of ["refresh-first", "refresh-recover"]) {
				await credentials.modify("anthropic", async () => ({
					type: "oauth", access: "fixture-expiring", refresh: phase, expires: Date.now() - 60_000,
				}));
				refresh[phase] = await wave(8, `fixture-${phase}`);
			}
			refresh.warm = await wave(2, "fixture-refresh-recover");
		} finally {
			globalThis.fetch = fetch;
		}
	}
	return { configured: Boolean(check), before, first, same, fresh, refresh };
}

export async function exercise(peer, registerOAuth = () => {}) {
	const origin = new URL(peer);
	if (origin.origin !== peer || origin.hostname !== "127.0.0.1" || origin.protocol !== "http:") {
		throw new Error("expected the loopback fixture");
	}
	const before = loads();
	const anthropic = await observeRoute(peer, "anthropic");
	const bedrock = await observeRoute(peer, "bedrock");
	const loaders = await observeLoaders(peer);
	const oauth = await observeOAuth(peer, registerOAuth);
	return { before, anthropic, bedrock, loaders, oauth, after: loads() };
}
