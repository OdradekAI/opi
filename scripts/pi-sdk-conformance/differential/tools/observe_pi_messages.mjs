import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { dirname, join } from "node:path";
import { pathToFileURL } from "node:url";

const [snapshot, input, peer] = process.argv.slice(2);
const origin = new URL(peer);
assert.equal(origin.origin, peer);
assert.equal(origin.protocol, "http:");
assert.equal(origin.hostname, "127.0.0.1");
const importer = pathToFileURL(join(dirname(snapshot), "package.json")).href;
const load = (suffix = "") => import(import.meta.resolve("@earendil-works/pi-ai" + suffix, importer));
const [root, direct, lazy, radius, transcript] = await Promise.all([
	load(), load("/api/pi-messages"), load("/api/pi-messages.lazy"), load("/providers/radius"), load("/utils/transcript"),
]);
const fixture = JSON.parse(await readFile(input, "utf8"));
const envKey = "fixture-radius-env";
const callKey = "fixture-radius-request";

function context(row) {
	if (!row.history) return { messages: [{ role: "user", content: "Continue", timestamp: 0 }] };
	return {
		systemPrompt: fixture.history.systemPrompt,
		tools: fixture.history.tools.map((name) => fixture.tools[name]),
		messages: fixture.history.messages.map(({ remove, ...message }, index) => ({
			...message,
			timestamp: index + 1,
			...(remove ? { toolsRemoved: remove.map((name) => ({ name })) } : {}),
			...(message.role === "assistant" ? { usage: fixture.usage } : {}),
		})),
	};
}

function result(message) {
	const { input, output, cacheRead, cacheWrite, cacheWrite1h, reasoning, totalTokens, cost } = message.usage;
	return {
		api: message.api, provider: message.provider, model: message.model, content: message.content,
		usage: [input, output, cacheRead, cacheWrite, cacheWrite1h ?? null, reasoning ?? null, totalTokens ?? null],
		cost: cost ? [cost.input, cost.output, cost.cacheRead, cost.cacheWrite, cost.total, cost.totalFromProvider ?? false] : null,
		stop: message.stopReason, error: message.errorMessage ?? null, responseId: message.responseId ?? null,
		responseModel: message.responseModel ?? null, thinking: message.providerThinkingLevel ?? null,
		rewrite: message.diagnostics?.find((diagnostic) => diagnostic.type === "pi_messages_rewrite")?.details ?? null,
		httpDiagnostic: message.diagnostics?.find((diagnostic) => diagnostic.type === "pi_messages_response_failure")?.details ?? null,
	};
}

async function observe(row) {
	const entry = row.entry ?? "simple";
	const baseUrl = peer + "/" + row.id + (row.baseSuffix ?? "");
	const env = {
		...(row.auth === "absent" ? {} : { RADIUS_API_KEY: envKey }),
		...(row.envRetention ? { PI_CACHE_RETENTION: row.envRetention } : {}),
	};
	const controller = new AbortController();
	const state = { id: row.id, phases: [], payloads: [], raw: [], events: [], preview: null, cleanup: null, refresh: null };
	const options = {
		...row.options, signal: controller.signal, env,
		apiKey: row.auth === "absent" ? undefined :
			row.auth === "request" || entry.startsWith("direct") || entry === "lazy" ? callKey : undefined,
		identity: ["overlay", "transform"].includes(row.headers) ? { userAgent: { custom: "fixture-radius-client/1" } } : undefined,
		headers: ["overlay", "transform"].includes(row.headers) ? { "X-Fixture-Mark": "first", "x-fixture-mark": "last", "x-fixture-drop": null } :
			row.headers === "protected" ? { authorization: "Bearer fixture-radius-header" } : undefined,
		...(row.headers === "transform" ? {
			async transformHeaders(headers) {
				state.phases.push(["headers"]);
				return { ...headers, "x-fixture-mark": "transformed", "x-fixture-keep": null };
			},
		} : {}),
		async onPayload(payload) {
			state.phases.push(["payload"]);
			state.payloads.push(structuredClone(payload));
			if (row.hook === "payload") throw new Error("fixture payload callback");
			if (row.hook === "replace") return { ...payload, options: { ...payload.options, temperature: 0.5 } };
		},
		async onResponse(response) {
			state.phases.push(["response", response.status, response.headers["x-pi-messages-fixture"] ?? null]);
			if (row.hook === "response") throw new Error("fixture response callback");
			if (row.cancel === "response") controller.abort();
		},
		async onProviderStreamEvent(event) {
			state.phases.push(["raw", event.type]);
			state.raw.push(structuredClone(event));
			if (row.hook === "raw" && event.type === "text_delta") throw new Error("fixture raw callback");
		},
	};
	let model = { ...fixture.model, api: "pi-messages", provider: "radius", baseUrl };
	if (["overlay", "transform"].includes(row.headers) && entry === "simple") {
		model = { ...model, headers: { "X-Fixture-Mark": "model", "X-Fixture-Drop": "drop", "X-Fixture-Keep": "keep" } };
	}
	const models = root.createModels({
		authContext: { async env(name) { return env[name]; }, async fileExists() { return false; } },
		credentials: new root.InMemoryCredentialStore(),
	});
	if (entry === "radius") {
		models.setProvider(radius.radiusProvider({ gateway: baseUrl }));
		const before = models.getModels("radius").map(({ id }) => id);
		const refreshed = await models.refresh({ providers: ["radius"], allowNetwork: true });
		assert.equal(refreshed.errors.size, 0, [...refreshed.errors.values()].join(", "));
		const after = models.getModels("radius");
		assert.deepEqual(after.map(({ id }) => id), [model.id]);
		model = after[0];
		state.refresh = [before, after.map(({ id, api }) => [id, api])];
	} else {
		models.setProvider(root.createProvider({
			id: "radius", baseUrl, models: [model], auth: radius.radiusProvider().auth,
			api: { "pi-messages": lazy.piMessagesApi() },
		}));
	}
	if (row.cancel === "before") controller.abort();
	const shorthand = context(row);
	const canonical = transcript.normalizeContext(shorthand);
	const stream = entry === "direct" ? direct.stream(model, canonical, options) :
		entry === "direct-simple" ? direct.streamSimple(model, canonical, options) :
		entry === "lazy" ? lazy.piMessagesApi().stream(model, canonical, options) :
		entry === "native" ? models.stream(model, shorthand, options) :
		models.streamSimple(model, shorthand, options);
	for await (const event of stream) {
		state.phases.push(["event", event.type]);
		state.events.push([
			event.type, event.contentIndex ?? null, event.toolCall ?? event.delta ?? event.content ?? event.reason ?? null,
		]);
		if (row.cancel === "delta" && event.type === "text_delta") controller.abort();
		if (row.reply === "tools" && event.type === "toolcall_delta") {
			state.preview = structuredClone(event.partial.content[event.contentIndex].arguments);
			await fetch(peer + "/preview/" + row.id).then((response) => assert.ok(response.ok));
		}
	}
	state.result = result(await stream.result());
	if (row.cancel === "response" || row.cancel === "delta") {
		state.cleanup = await fetch(peer + "/cleanup/" + row.id).then((response) => response.json());
	}
	return state;
}

const cases = [];
for (const row of fixture.cases) cases.push(await observe(row));
const builtin = radius.radiusProvider();
const alias = radius.radiusProvider({ id: "fixture-radius", name: "Fixture Radius" });
console.log(JSON.stringify({
	public: {
		direct: Object.keys(direct).sort(),
		lazy: Object.keys(lazy).sort(),
		factory: Object.keys(radius).sort(),
		rootRuntime: Object.keys(root).filter((key) => key.startsWith("PiMessages") || key === "piMessagesApi"),
		catalog: builtin.getModels().map(({ id, api }) => [id, api]).sort(),
		alias: [alias.id, alias.name, alias.getModels().every(({ provider }) => provider === alias.id)],
	},
	cases,
}));
