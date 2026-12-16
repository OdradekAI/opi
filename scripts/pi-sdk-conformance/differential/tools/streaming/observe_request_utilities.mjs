import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { dirname } from "node:path";
import { setImmediate as tick } from "node:timers/promises";
import { piPackage } from "../pi_runtime.mjs";
import { observeAgent } from "../agent/observe_agent_call.mjs";

const [target, input, peer, requestedVersion, selection] = process.argv.slice(2);
// The standalone utilities replay passes the release snapshot without a version.
const install = requestedVersion ? target : dirname(target);
const version = requestedVersion ?? "1.6.1";
const origin = new URL(peer);
assert.equal(origin.protocol, "http:");
assert.equal(origin.hostname, "127.0.0.1");
assert.equal(origin.origin, peer);
const parallelOnly = selection === "parallel-chat";
const load = piPackage(install, version, "@earendil-works/pi-ai");
const entries = ["api/simple-options", "utils/headers", "utils/hash", "utils/string-enum", "utils/uuid"];
const [api, headers, hash, enumeration, uuid] = parallelOnly ? [] : await Promise.all(entries.map(load));
const [root, chat, responses, anthropic] = await Promise.all([
	load(), load("api/openai-completions.lazy"),
	...(parallelOnly ? [] : [load("api/openai-responses.lazy"), load("api/anthropic-messages.lazy")]),
]);
const agentImports = process.env.OPI_AGENT_LANE ? await Promise.all([
	piPackage(install, version, "@earendil-works/pi-agent-core")(),
	load("utils/transcript"),
]) : undefined;
const fixture = JSON.parse(await readFile(input, "utf8"));
const summarize = (rows, fn) => Object.fromEntries(rows.map((test) => [test.id, fn(test)]));
const cost = { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 };
const adapters = {
	chat: ["openai", "openai-completions", "gpt-4o-mini", chat.openAICompletionsApi],
	responses: ["openai", "openai-responses", "gpt-4o-mini", responses?.openAIResponsesApi],
	anthropic: ["anthropic", "anthropic-messages", "claude-sonnet-4-5", anthropic?.anthropicMessagesApi],
};
const model = (route, baseUrl, overrides) => {
	const [provider, api, id] = adapters[route];
	return { provider, api, id, name: id, baseUrl, reasoning: false, input: ["text"], cost, ...fixture.model, ...overrides };
};
const context = (chars) => ({ messages: [{ role: "user", content: chars === undefined ? "hello" : "x".repeat(chars), timestamp: 1 }] });
const capture = (options) => Object.fromEntries(Object.entries(options).filter(([, value]) => value !== undefined));
const represent = (value) => value ?? null;

const utility = parallelOnly ? null : observeUtilities();

function observeUtilities() {
	const forwarding = {
		temperature: 0, samplingParams: { top_k: 0, top_p: null }, maxTokens: 7, apiKey: "synthetic-base",
		signal: new AbortController().signal, telemetry: {}, fetch: async () => new Response(), transport: "sse",
		cacheRetention: "none", sessionId: "fixture-session", disableContinuation: true, headers: { "x-fixture": null },
		identity: { userAgent: "fixture" }, onPayload() {}, onResponse() {}, onProviderStreamEvent() {},
		timeoutMs: 0, websocketConnectTimeoutMs: 4321, maxRetries: 0, maxRetryDelayMs: 0,
		metadata: { user_id: "fixture" }, env: { FIXTURE: "value" },
		reasoning: "low", thinkingBudgets: { low: 33 }, toolChoice: "none",
	};
	const plain = model("chat", peer, {});
	const forwarded = api.buildBaseOptions(plain, context(), forwarding, "synthetic-explicit");
	const referenceFields = ["signal", "telemetry", "fetch", "headers", "identity", "onPayload", "onResponse", "onProviderStreamEvent", "metadata", "env"];
	const baseOptions = {
		defaults: capture(api.buildBaseOptions(plain, context())),
		full: capture(Object.fromEntries(Object.entries(forwarded).filter(([key]) => !referenceFields.includes(key)))),
		references: Object.fromEntries(referenceFields.map((key) => [key, forwarded[key] === forwarding[key]])),
		missing: ["reasoning", "thinkingBudgets", "toolChoice", "transformHeaders"].filter((key) => !(key in forwarded)),
		keyFallback: api.buildBaseOptions(plain, context(), forwarding, "").apiKey,
	};

	const now = Date.now;
	const ids = [];
	try {
		for (const test of fixture.uuid) {
			Date.now = () => test.ms;
			try {
				ids.push({ value: uuid.uuidv7(test.mode === "follower" ? test.ms : undefined) });
			} catch (error) {
				ids.push({ error: error.name, detail: error.message });
			}
		}
	} finally {
		Date.now = now;
	}
	const uuidNumberFailures = [-1, 0.25, NaN, Infinity].map((value) => {
		try { uuid.uuidv7(value); return "accepted"; } catch (error) { return error.name; }
	});
	return {
		baseOptions,
		constants: { budgets: api.DEFAULT_THINKING_BUDGETS, minAnswer: api.MIN_ANSWER_TOKENS },
		undefinedReasoning: api.clampReasoning(undefined) ?? null,
		clamps: summarize(fixture.clamps, (test) => api.clampMaxTokensToContext(model("chat", peer, { contextWindow: test.window }), context(test.chars), test.asked)),
		sampling: summarize(fixture.sampling, (test) => represent(api.resolveSamplingParams(model("chat", peer, fixture.samplingModels[test.model]), test.level, test.request))),
		budgets: summarize(fixture.budgets, (test) => ({
			level: api.clampReasoning(test.level), budget: api.thinkingBudgetForLevel(test.level, test.custom),
			answerRoom: api.clampThinkingBudgetToAnswerRoom(api.thinkingBudgetForLevel(test.level, test.custom), test.ceiling),
			adjust: api.adjustMaxTokensForThinking(test.base, test.max, test.level, test.custom),
		})),
		entries: summarize(fixture.headerEntries, (test) => headers.headersToRecord(new Headers(test.pairs))),
		merges: summarize(fixture.headerMerges, (test) => {
			const merged = headers.providerHeadersToRecord(...test.sources.map((source) => source ? Object.fromEntries(source) : undefined));
			return merged ? Object.entries(merged) : null;
		}),
		hashes: fixture.hashes.map(hash.shortHash),
		enums: summarize(fixture.enums, (test) => enumeration.StringEnum(test.values, { description: test.description, default: test.default })),
		ids, uuidNumberFailures,
	};
}

const rawName = (event) => event.type ?? (event.choices?.[0]?.delta?.content ? "chat:text" : "chat:other");
const callbackHeaders = (response) => Object.fromEntries(Object.entries(response.headers).filter(([name]) =>
	name.startsWith("x-fixture-") || name === "set-cookie" || name === "retry-after-ms"));

async function observe(test) {
	const path = `${peer}/${test.id}${test.route === "anthropic" ? "" : "/v1"}`;
	const resolvedClamp = fixture.clamps.find(({ id }) => id === test.clamp);
	const selected = model(test.route, path, {
		...fixture.samplingModels[test.samplingModel ?? "absent"],
		...(test.level && !test.samplingModel ? { reasoning: true, thinkingLevelMap: { xhigh: "xhigh" } } : {}),
		contextWindow: test.window ?? resolvedClamp?.window ?? fixture.model.contextWindow,
		maxTokens: test.modelMax ?? fixture.model.maxTokens,
		...(test.headers ? { headers: { "X-Fixture-Key": "catalog", "X-Fixture-Drop": "catalog", "X-Fixture-Keep": "catalog", "X-Fixture-Auth": "catalog" } } : {}),
		compat: test.route === "chat" ? { supportsStore: false, maxTokensField: "max_tokens", supportsDeveloperRole: false,
			...(test.budgetField ? { thinkingTokenBudgetField: "thinking_token_budget" } : {}) } : {},
	});
	const timeline = [], stages = [], events = [], http = [], payload = [];
	const stage = (value) => { stages.push(value); timeline.push(value); };
	const enter = async (phase, label = phase) => {
		stage(`${label}:enter`);
		await tick();
		if (test.fail === phase) throw new Error(`fixture-${phase}-failure`);
		stage(`${label}:exit`);
	};
	const models = root.createModels();
	const [, , , factory] = adapters[test.route];
	models.setProvider(root.createProvider({
		id: selected.provider, models: [selected], api: { [selected.api]: factory() },
		auth: { apiKey: { name: "synthetic", async resolve() {
			stage("auth");
			if (test.fail === "auth") return undefined;
			return { source: "fixture", auth: { apiKey: "synthetic-default",
				...(test.headers ? { headers: { "X-Fixture-Auth": "resolver", "X-Fixture-Key": "resolver" } } : {}) } };
		} } },
	}));
	const ctx = context(resolvedClamp?.chars);
	if (test.tool) {
		ctx.tools = [{ name: "calculate", description: "Calculate", parameters: {
			type: "object", properties: { operation: utility.enums.plain }, required: ["operation"],
		} }];
	}
	const controller = new AbortController();
	if (test.fail === "abort") controller.abort();
	const callHeaders = test.headers ? { "x-fixture-key": "call", "x-fixture-drop": null, "x-fixture-empty": "" } : {};
	if (test.fail === "invalid-header") callHeaders["not a header"] = "value";
	if (test.fail === "protected-header") callHeaders.Authorization = "Bearer synthetic-header";
	const options = {
		apiKey: test.apiKey, signal: controller.signal, cacheRetention: test.id.endsWith("-default") ? undefined : "none", temperature: test.temperature,
		maxTokens: test.maxTokens ?? resolvedClamp?.asked, reasoning: test.level, samplingParams: test.requestSampling,
		thinkingBudgets: test.budget === undefined ? undefined : { [api.clampReasoning(test.level)]: test.budget },
		headers: Object.keys(callHeaders).length ? callHeaders : undefined, metadata: test.metadata,
		maxRetries: test.maxRetries, maxRetryDelayMs: test.maxRetryDelayMs, timeoutMs: test.timeoutMs,
		transformHeaders: test.transform ? async (present) => {
			stage(`header-option:${present["x-fixture-key"] ?? "missing"}`);
			await enter("headers");
			return { ...present, "x-fixture-transform": "applied" };
		} : undefined,
		fetch: test.customFetch ? async (input, init) => {
			const request = new Request(input, init);
			assert.equal(new URL(request.url).origin, peer);
			stage(`fetch:${request.method}`);
			return fetch(request);
		} : undefined,
		async onPayload(value, actual) {
			assert.equal(actual.id, selected.id);
			payload.push(structuredClone(value));
			await enter("payload");
			return test.payloadReplace ? { ...value, fixture_marker: "replaced" } : undefined;
		},
		async onResponse(response, actual) {
			assert.equal(actual.id, selected.id);
			http.push({ status: response.status, headers: callbackHeaders(response) });
			await enter("response", `response:${response.status}`);
		},
		async onProviderStreamEvent(value, actual) {
			assert.equal(actual.id, selected.id);
			await enter("raw", `raw:${rawName(value)}`);
		},
	};
	if (agentImports) {
		const [{ Agent }, transcript] = agentImports;
		if (test.parallel) {
			ctx.tools = test.tools.map(({ input_schema, ...def }) => ({ ...def, parameters: input_schema }));
		}
		const normalized = transcript.normalizeContext(ctx);
		const currentTools = transcript.getCurrentTools(normalized.messages);
		const result = await observeAgent(Agent, models, selected, normalized, options, {
			timeline, currentTools,
		}, test.parallel ? parallelGate(currentTools, timeline) : undefined);
		return { id: test.id, ...result, stages, timeline, payload, http };
	}
	const stream = test.nativeBudgets
		? models.stream(selected, ctx, { ...options, reasoningEffort: test.level, thinkingBudgets: test.nativeBudgets })
		: models.streamSimple(selected, ctx, options);
	for await (const event of stream) {
		events.push(event.type);
		timeline.push(`event:${event.type}`);
	}
	const result = await stream.result();
	return { id: test.id, stages, timeline, payload, http, events, stop: result.stopReason, text: root.contentText(result.content), error: result.errorMessage ?? null };
}

function parallelGate(declarations, timeline) {
	const aStarted = Promise.withResolvers();
	const releaseA = Promise.withResolvers();
	const aReady = Promise.withResolvers();
	return {
		tools: declarations.map((definition) => ({
			...definition, label: definition.name,
			async execute(id, args) {
				timeline.push("exec:" + id);
				if (id === "call_a") {
					assert.deepEqual(args, { n: 1 });
					aStarted.resolve();
					await releaseA.promise;
					timeline.push("ready:call_a");
					aReady.resolve();
				} else {
					assert.equal(id, "call_b");
					assert.deepEqual(args, { n: 2 });
					await aStarted.promise;
					timeline.push("ready:call_b");
				}
				return { content: [{ type: "text", text: "result-" + args.n }] };
			},
		})),
		async onEvent(event) {
			if (event.type === "tool_execution_end" && event.toolCallId === "call_b") {
				assert.equal(timeline.includes("ready:call_a"), false);
				releaseA.resolve();
				await aReady.promise;
			}
		},
	};
}

const rows = [];
for (const test of fixture.requests) {
	if (agentImports && test.nativeBudgets) continue;
	rows.push(await observe(test));
}
if (parallelOnly) {
	assert.ok(agentImports && fixture.requests.length === 1 && fixture.requests[0].parallel);
	console.log(JSON.stringify({ rows }));
} else {
	const exports = Object.fromEntries(entries.map((name, i) => [name, Object.keys([api, headers, hash, enumeration, uuid][i]).sort()]));
	console.log(JSON.stringify({ utility, rows, exports,
		rootReexports: { StringEnum: root.StringEnum === enumeration.StringEnum, uuidv7: root.uuidv7 === uuid.uuidv7 } }));
}
