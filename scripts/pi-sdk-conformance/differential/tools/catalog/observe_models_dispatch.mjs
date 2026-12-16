// Observe the published Pi Models facade against a synthetic loopback peer.
import { readFile } from "node:fs/promises";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

const [dist, fixture, peer] = process.argv.slice(2);
const origin = new URL(peer);
if (origin.protocol !== "http:" || origin.hostname !== "127.0.0.1") {
	throw new Error("Expected an HTTP loopback peer");
}
const { cases } = JSON.parse(await readFile(fixture, "utf8"));
const load = (entry) => import(pathToFileURL(join(dist, entry + ".js")).href);
const { createModels, createProvider, InMemoryCredentialStore, hasApi } = await load("index");
const { openaiProvider } = await load("providers/openai");
const { openAICompletionsApi } = await load("api/openai-completions.lazy");
const { openAIResponsesApi } = await load("api/openai-responses.lazy");
const chat = "openai-completions";
const responses = "openai-responses";

const request = globalThis.fetch;
function loopbackFetch(input, init) {
	const url = new URL(input instanceof Request ? input.url : input);
	if (url.origin !== origin.origin || url.username || url.password) {
		throw new Error("Unexpected fixture request destination");
	}
	return request(input, { ...init, redirect: "error" });
}

function model(spec) {
	return {
		id: spec.model ?? "gpt-4o-mini",
		name: "Dispatch fixture",
		provider: spec.provider,
		api: spec.wire === "responses" ? responses : chat,
		baseUrl: new URL("/" + spec.provider + "/v1", origin).href,
		reasoning: false,
		input: ["text"],
		contextWindow: spec.window ?? 100000,
		maxTokens: spec.output ?? 4096,
		cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
		headers: { "x-layer": "model", "x-drop": "discard", "x-model": "declared" },
		compat: spec.wire === "responses" ? { supportsMidConvoSystemMessages: false } : {
			supportsStore: true,
			supportsMidConvoSystemMessages: false,
			maxTokensField: "max_completion_tokens",
			requiresToolsWithToolHistory: spec.requireToolsWithHistory ?? false,
		},
	};
}

const tool = (name, description, field) => ({
	name, description,
	parameters: { type: "object", properties: { [field]: { type: "string" } }, required: [field], additionalProperties: false },
});
const usage = (input) => ({
	input, output: 0, cacheRead: 0, cacheWrite: 0, totalTokens: input,
	cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
});
function context(spec, selected) {
	const user = { role: "user", content: "Dispatch this", timestamp: 1 };
	const assistant = {
		role: "assistant", api: selected.api, provider: selected.provider, model: selected.id,
		content: [{ type: "text", text: "Prior reply" }], stopReason: "stop",
		timestamp: 2, usage: usage(spec.anchor ?? 0),
	};
	if (spec.anchor !== undefined) return { messages: [user, assistant] };
	if (spec.tools === "delta") return {
		systemPrompt: "Initial policy",
		tools: [tool("retired", "Remove this", "old"), tool("lookup", "Old lookup", "old")],
		messages: [user, {
			role: "system", content: "Revised policy", timestamp: 2,
			toolsRemoved: [{ name: "retired" }],
			toolsAdded: [tool("lookup", "Current lookup", "sku"), tool("summarize", "Summarize this", "source")],
		}, { role: "user", content: "Use the current tools", timestamp: 3 }],
	};
	if (spec.tools === "base") return {
		messages: [user], tools: [tool("lookup", "Current lookup", "sku")],
	};
	if (spec.tools === "history") return {
		messages: [user, {
			...assistant, stopReason: "toolUse",
			content: [{ type: "toolCall", id: "call_prior", name: "retired", arguments: { old: "x" } }],
		}, {
			role: "toolResult", toolCallId: "call_prior", toolName: "retired",
			content: [{ type: "text", text: "Prior tool result" }], isError: false, timestamp: 3,
		}],
	};
	return { messages: [user] };
}

function setup(spec, trace, authEntered) {
	const base = new InMemoryCredentialStore();
	const credentials = {
		read: (id, options) => {
			if (id === "openai") trace.push("store");
			return base.read(id, options);
		},
		list: (...args) => base.list(...args),
		modify: (...args) => base.modify(...args),
		delete: (...args) => base.delete(...args),
	};
	const models = createModels({
		credentials,
		authContext: {
			env: async (name) => {
				if (name !== "OPENAI_API_KEY") return undefined;
				trace.push("ambient");
				return spec.auth === "missing" ? undefined : "synthetic-ambient";
			},
			fileExists: async () => false,
		},
	});
	for (const id of ["dispatch-a", "dispatch-b"]) {
		const catalog = [model({ provider: id })];
		const api = { [chat]: openAICompletionsApi() };
		if (id === "dispatch-a") {
			catalog.push(model({ provider: id, wire: "responses", model: "gpt-4.1-mini" }));
			api[responses] = openAIResponsesApi();
		}
		models.setProvider(createProvider({
			id, models: catalog, api,
			auth: { apiKey: {
				name: "Synthetic key",
				async resolve({ signal }) {
					trace.push("auth");
					authEntered.resolve();
					if (spec.failure === "authCancelled") {
						await new Promise((resolve) => signal.addEventListener("abort", resolve, { once: true }));
						signal.throwIfAborted();
					}
					return {
						source: "fixture",
						auth: { apiKey: "synthetic-" + id, headers: { "X-Layer": "resolver", "x-resolver": id } },
					};
				},
			} },
		}));
	}
	models.setProvider(openaiProvider());
	return { base, models };
}

function summarize(message, outcome) {
	return {
		outcome,
		provider: message.provider, model: message.model, wire: message.api, stop: message.stopReason,
		text: message.content.filter((entry) => entry.type === "text").map((entry) => entry.text).join(""),
		responseId: message.responseId ?? null,
		usage: [message.usage.input, message.usage.output, message.usage.cacheRead, message.usage.cacheWrite],
		error: message.errorMessage ?? null,
	};
}

async function observe(spec) {
	const trace = [];
	const authEntered = Promise.withResolvers();
	const payloadEntered = Promise.withResolvers();
	const { base, models } = setup(spec, trace, authEntered);
	if (spec.auth === "stored" || spec.auth === "explicit") {
		await base.modify("openai", async () => ({ type: "api_key", key: "synthetic-stored" }));
	}
	const selected = model(spec.wire === "responses" && spec.provider === "dispatch-a"
		? { ...spec, model: "gpt-4.1-mini" } : spec);
	const ctrl = new AbortController();
	if (spec.failure === "preCancelled") ctrl.abort();
	const options = {
		fetch: loopbackFetch, signal: ctrl.signal, maxRetries: 0, cacheRetention: "none",
		temperature: spec.temperature, maxTokens: spec.maxTokens, serviceTier: spec.tier,
		toolChoice: spec.choice === "named"
			? selected.api === chat ? { type: "function", function: { name: "lookup" } } : { type: "function", name: "lookup" }
			: spec.choice,
		apiKey: spec.auth === "explicit" ? "synthetic-explicit" : undefined,
		env: ["scoped", "stored", "explicit"].includes(spec.auth) ? { OPENAI_API_KEY: "synthetic-scoped" } : undefined,
		headers: { "x-layer": "call", "X-Drop": null, "x-dispatch-case": spec.id },
		async transformHeaders(headers) {
			trace.push("headers");
			if (spec.failure === "headers") throw new Error("fixture-header-denied");
			return {
				...headers,
				"x-transformed": headers["x-layer"] ?? "missing",
				...(spec.failure === "protected" ? { authorization: "Bearer synthetic-override" } : {}),
			};
		},
		onPayload(body) {
			trace.push("payload");
			payloadEntered.resolve();
			if (spec.failure === "payload") throw new Error("fixture-payload-denied");
			return { ...body, user: "fixture-transformed-payload" };
		},
		onResponse(response) {
			trace.push("response:" + response.status);
		},
	};
	const catalogMember = models.getModel(selected.provider, selected.id)?.api === selected.api;
	const pending = models[spec.entry](selected, context(spec, selected), options);
	if (spec.failure === "authCancelled") {
		await authEntered.promise;
		ctrl.abort();
	}
	if (spec.eager) await payloadEntered.promise;
	const events = [];
	let result;
	if (spec.entry.startsWith("stream")) {
		for await (const event of pending) events.push(event.type);
		result = await pending.result();
	} else {
		result = await pending;
	}
	trace.push("settled");
	return {
		id: spec.id, catalogMember, exactApi: hasApi(selected, selected.api),
		eager: spec.eager ?? false, trace, events,
		result: summarize(result, "message"),
	};
}

const rows = [];
for (const spec of cases) rows.push(await observe(spec));
console.log(JSON.stringify(rows));
