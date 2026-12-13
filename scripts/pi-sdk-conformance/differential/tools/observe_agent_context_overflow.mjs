import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { dirname, join } from "node:path";
import { pathToFileURL } from "node:url";
import { fixtureContext, fixtureMessage } from "./context_estimate_cases.mjs";

const [snapshot, input, peer] = process.argv.slice(2);
assert.equal(new URL(peer).origin, peer);
assert.equal(new URL(peer).hostname, "127.0.0.1");
assert.equal(new URL(peer).protocol, "http:");
const packageRoot = pathToFileURL(join(dirname(snapshot), "package.json")).href;
const load = (name) => import(import.meta.resolve("@earendil-works/" + name, packageRoot));
const [{ Agent }, ai, estimator, { getCurrentTools, normalizeContext }, overflow] = await Promise.all([
	load("pi-agent-core"), load("pi-ai"), load("pi-ai/utils/estimate"),
	load("pi-ai/utils/transcript"), load("pi-ai/utils/overflow"),
]);
const fixture = JSON.parse(await readFile(input, "utf8"));
const adapters = Object.fromEntries(await Promise.all(Object.entries(fixture.routes).map(async ([route, spec]) =>
	[route, await load("pi-ai/api/" + spec.api)])));
const cost = { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 };
const history = (id) => normalizeContext(fixtureContext(fixture.context, id)).messages.slice();
const tail = () => fixtureMessage(fixture.context, "tail");

function summarize(message) {
	const { role, content, usage } = message;
	const text = typeof content === "string" ? content : ai.contentText(content);
	return role === "assistant" ? [role, text, message.stopReason, estimator.calculateContextTokens(usage)] : [role, text];
}

function classify(message, model, desired) {
	const { input, output, cacheRead, cacheWrite } = message.usage;
	return {
		stop: message.stopReason, overflow: overflow.isContextOverflow(message, model.contextWindow),
		withoutWindow: overflow.isContextOverflow(message), recoverable: overflow.isRecoverableLength(message, desired),
		usage: [input, output, cacheRead, cacheWrite], total: estimator.calculateContextTokens(message.usage),
		provider: message.provider, model: message.model, api: message.api, text: ai.contentText(message.content),
	};
}

async function control(path) {
	const response = await fetch(peer + path);
	assert.equal(response.status, 204);
}

async function run(test) {
	const route = fixture.routes[test.route];
	const model = {
		id: route.model, api: route.api, name: route.model, provider: test.provider, reasoning: false,
		input: test.input ?? ["text"], cost, baseUrl: peer + "/" + test.id + route.base,
		contextWindow: test.window ?? 10000, maxTokens: test.modelMax,
		...(test.route === "chat" ? { compat: { supportsStore: false, maxTokensField: "max_tokens",
			supportsDeveloperRole: false, supportsUsageInStreaming: true } } : {}),
	};
	const models = ai.createModels();
	models.setProvider(ai.createProvider({
		id: test.provider, models: [model], api: { [model.api]: adapters[test.route] },
		auth: { apiKey: { name: "synthetic", async resolve() {
			return { source: "fixture", auth: { apiKey: "synthetic-overflow" } };
		} } },
	}));
	const initial = history(test.history);
	const compacted = history(fixture.compacted);
	compacted[compacted.length - 1] = initial.at(-1);
	const tools = getCurrentTools(initial).map((definition) => ({
		...definition, label: definition.name,
		async execute() { throw new Error("the anchor fixture must not execute a tool"); },
	}));
	const steps = [], estimates = [], finishes = [], terminals = [], payloads = [], runs = [];
	let headerControl;
	const agent = new Agent({
		initialState: { model, tools },
		streamFn: (selected, context, options) => models.streamSimple(selected, context, {
			...options, maxTokens: test.maxTokens, cacheRetention: "none", maxRetries: test.retries ?? 0,
			env: { AWS_REGION: "us-west-2", AWS_MAX_ATTEMPTS: "1", AWS_BEDROCK_FORCE_HTTP1: "1" },
		}),
		transformContext: async (messages) => {
			estimates.push(estimator.estimateContextTokens(normalizeContext({ messages })));
			steps.push("estimate");
			return messages;
		},
		onPayload(body) {
			steps.push("payload");
			payloads.push(structuredClone(body));
			if (test.cancel === "headers") {
				headerControl = control("/sent/" + test.id).then(() => {
					steps.push("cancel:headers");
					agent.abort();
				});
				// Keep a rejected control request observable through the awaited handle.
				headerControl.catch(() => agent.abort());
			}
		},
		onResponse(head) {
			steps.push("response:" + head.status);
			if (test.cancel === "response") {
				steps.push("cancel:response");
				agent.abort();
			}
		},
		onProviderStreamEvent(raw) {
			if (test.cancel === "trailer" && raw.opi_fixture_barrier === true) {
				steps.push("cancel:trailer");
				agent.abort();
			}
		},
		finishTurn(turn) {
			const verdict = classify(turn.message, model, test.maxTokens ?? model.maxTokens);
			finishes.push({ verdict, history: turn.context.messages.map(summarize) });
			steps.push("finish:" + verdict.stop);
			if (test.mode === "refresh") return { action: finishes.length < 3 ? "continue" : "end" };
			if (verdict.stop === "error" && verdict.withoutWindow) return { action: "continue" };
			if (test.mode === "turn" && finishes.length === 1 && verdict.recoverable) return { action: "continue" };
			return { action: "end" };
		},
		prepareNextTurnWithContext(turn) {
			steps.push("prepare");
			if (test.cancelPrepare) agent.abort();
			return { context: { ...turn.context, messages: finishes.length === 1
				? compacted.slice() : [...turn.context.messages, tail()] } };
		},
	});
	agent.state.messages = initial.slice();
	agent.subscribe(async (event) => {
		if (event.type === "message_update") {
			const kind = event.assistantMessageEvent.type;
			steps.push("update:" + kind);
			if (kind === "text_delta" && test.cancel === "trailer") await control("/ack/" + test.id);
			if (kind === "text_delta" && test.cancel === "delta") {
				steps.push("cancel:delta");
				agent.abort();
			}
		} else {
			steps.push(event.type);
		}
		if (event.type === "turn_end")
			terminals.push(classify(event.message, model, test.maxTokens ?? model.maxTokens));
	});
	async function invoke() {
		await agent.continue();
		await headerControl;
		steps.push("settled");
		runs.push(agent.state.messages.map(summarize));
	}
	await invoke();
	const first = finishes[0].verdict;
	if (test.mode === "restart" && first.stop === "error" && first.withoutWindow) {
		steps.push("replace");
		agent.state.messages = compacted.slice();
		await invoke();
	}
	return { id: test.id, initial: initial.map(summarize), steps, payloads, estimates, finishes, terminals, runs };
}

const rows = [];
for (const test of fixture.cases) rows.push(await run(test));
console.log(JSON.stringify({ rows }));
