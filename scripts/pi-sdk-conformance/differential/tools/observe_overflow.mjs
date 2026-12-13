import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { dirname, join } from "node:path";
import { pathToFileURL } from "node:url";

const [snapshot, input, peer] = process.argv.slice(2);
const origin = new URL(peer);
assert.equal(origin.protocol, "http:");
assert.equal(origin.hostname, "127.0.0.1");
assert.equal(origin.origin, peer);
const packageRoot = pathToFileURL(join(dirname(snapshot), "package.json")).href;
const load = (suffix = "") => import(import.meta.resolve("@earendil-works/pi-ai" + suffix, packageRoot));
const [root, overflow] = await Promise.all([load(), load("/utils/overflow")]);
const fixture = JSON.parse(await readFile(input, "utf8"));
const apis = Object.fromEntries(await Promise.all(Object.entries(fixture.routes).map(async ([route, spec]) =>
	[route, await load("/api/" + spec.api)])));
const cost = { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 };
const token = "synthetic-overflow";
const patterns = overflow.getOverflowPatterns();
const fresh = overflow.getOverflowPatterns();
const elementsShared = fresh.every((pattern, index) => pattern === patterns[index]);
fresh.pop();
const exports = Object.keys(overflow).sort();

function decide(message, window, desired) {
	return {
		overflow: overflow.isContextOverflow(message, window),
		withoutWindow: overflow.isContextOverflow(message),
		recoverable: overflow.isRecoverableLength(message, desired),
	};
}

function assistant(provider, stopReason, errorMessage, spec = {}) {
	const { input = 0, output = 0, cacheRead = 0, cacheWrite = 0, total = 0 } = spec;
	return {
		role: "assistant", content: [], provider, model: "fixture", api: "openai-completions", timestamp: 0,
		stopReason, errorMessage, usage: { input, output, cacheRead, cacheWrite, totalTokens: total, cost },
	};
}

const diagnostics = Object.fromEntries(fixture.diagnostics.map(([id, provider, message]) => {
	const hits = patterns.flatMap((pattern, index) => message !== null && pattern.test(message) ? [index + 1] : []);
	return [id, { ...decide(assistant(provider, "error", message ?? undefined), 10000, 64), hits }];
}));
const usage = Object.fromEntries(fixture.usage.map((test) => [test.id, decide(
	assistant("fixture", test.stop, test.message, test), test.window === null ? undefined : test.window ?? 10000, test.desired ?? 64,
)]));
const missingOutput = assistant("fixture", "length");
delete missingOutput.usage.output;
const missingUsage = assistant("fixture", "length");
delete missingUsage.usage;
let missingUsageResult;
try {
	overflow.isRecoverableLength(missingUsage, 64);
} catch (error) {
	missingUsageResult = error.name;
}

async function call(test) {
	const { model: id, api, base } = fixture.routes[test.route];
	const model = {
		id, api, name: id, provider: test.provider, reasoning: false, input: ["text"], cost,
		baseUrl: peer + "/" + test.id + base, contextWindow: 10000, maxTokens: 64,
		...(test.route === "chat" ? { compat: { supportsStore: false, maxTokensField: "max_tokens",
			supportsDeveloperRole: false, supportsUsageInStreaming: true } } : {}),
	};
	const models = root.createModels();
	models.setProvider(root.createProvider({
		id: test.provider, models: [model], api: { [api]: apis[test.route] },
		auth: { apiKey: { name: "synthetic", async resolve() {
			return { source: "fixture", auth: { apiKey: token } };
		} } },
	}));
	const controller = new AbortController();
	const trace = [], payload = [], events = [];
	const options = {
		maxTokens: 64, maxRetries: test.retries ?? 0, cacheRetention: "none", signal: controller.signal,
		env: { AWS_REGION: "us-west-2", AWS_MAX_ATTEMPTS: "1", AWS_BEDROCK_FORCE_HTTP1: "1" },
		onPayload(body) { trace.push("payload"); payload.push(structuredClone(body)); },
		onResponse(head) {
			trace.push("response:" + head.status);
			if (test.cancel === "response") controller.abort();
		},
	};
	if (test.cancel === "before") controller.abort();
	const stream = models.streamSimple(model, { messages: [{ role: "user", content: "Continue", timestamp: 0 }] }, options);
	for await (const event of stream) {
		events.push(event.type);
		trace.push("event:" + event.type);
		if (test.cancel === "delta" && event.type === "text_delta") controller.abort();
	}
	const result = await stream.result();
	const { input, output, cacheRead, cacheWrite } = result.usage;
	return {
		id: test.id, trace, payload, events, stop: result.stopReason,
		rawStop: result.rawStopReason ?? null, responseId: result.responseId ?? null,
		provider: result.provider, model: result.model, text: root.contentText(result.content),
		usage: [input, output, cacheRead, cacheWrite], errorMessage: result.errorMessage ?? null,
		retryable: root.isRetryableAssistantError(result), ...decide(result, model.contextWindow, model.maxTokens),
	};
}

const rows = [];
for (const test of fixture.wire) rows.push(await call(test));
console.log(JSON.stringify({
	exports, rootReexports: exports.filter((name) => overflow[name] === root[name]),
	patterns: { expressions: patterns.map(({ source, flags }) => [source, flags]),
		freshArray: fresh !== patterns && fresh.length + 1 === patterns.length, elementsShared },
	diagnostics, usage, rows,
	untyped: { missingUsage: missingUsageResult, missingOutput: overflow.isRecoverableLength(missingOutput, 64) },
}));
