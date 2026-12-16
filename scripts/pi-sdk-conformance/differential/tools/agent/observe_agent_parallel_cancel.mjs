import { performance } from "node:perf_hooks";
import { readFile } from "node:fs/promises";
import { resolve } from "node:path";
import { pathToFileURL } from "node:url";

const [install, callsText] = process.argv.slice(2);
const calls = Number.parseInt(callsText ?? "32", 10);
if (!Number.isInteger(calls) || calls < 1) throw new Error("calls must be a positive integer");

async function load(name) {
	const root = resolve(install, "node_modules", "@earendil-works", name);
	const metadata = JSON.parse(await readFile(resolve(root, "package.json"), "utf8"));
	return import(pathToFileURL(resolve(root, metadata.exports["."].import)).href);
}

const [{ agentLoop }, { createAssistantMessageEventStream }] = await Promise.all([
	load("pi-agent-core"),
	load("pi-ai"),
]);

const started = { value: 0 };
const ended = { value: 0 };
let wake;
const startedSignal = new Promise((resolve) => {
	wake = resolve;
});
const tool = {
	name: "cancel_probe",
	label: "Cancellation probe",
	description: "waits for cancellation",
	parameters: { type: "object", properties: {} },
	async execute(_toolCallId, _args, signal) {
		started.value += 1;
		if (started.value === calls) wake();
		try {
			await new Promise((resolve) => {
				if (signal?.aborted) return resolve();
				signal?.addEventListener("abort", resolve, { once: true });
			});
			throw new Error("cancelled");
		} finally {
			ended.value += 1;
		}
	},
};

const usage = { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, totalTokens: 0,
	cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 } };
const model = {
	id: "mock", name: "mock", api: "openai-responses", provider: "openai",
	baseUrl: "https://example.invalid", reasoning: false, input: ["text"],
	cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 }, contextWindow: 8192,
	maxTokens: 2048,
};
const message = {
	role: "assistant",
	content: Array.from({ length: calls }, (_, index) => ({
		type: "toolCall", id: `cancel-${index}`, name: "cancel_probe", arguments: {},
	})),
	api: "openai-responses", provider: "openai", model: "mock", usage,
	stopReason: "toolUse", timestamp: Date.now(),
};
let invocation = 0;
const streamFn = () => {
	const stream = createAssistantMessageEventStream();
	queueMicrotask(() => {
		if (invocation === 0) stream.push({ type: "done", reason: "toolUse", message });
		invocation += 1;
	});
	return stream;
};
const controller = new AbortController();
const config = {
	model,
	convertToLlm: (messages) => messages,
	finishTurn: async (_turn, signal) => (signal?.aborted ? { action: "end" } : undefined),
};
const stream = agentLoop(
	[{ role: "user", content: "cancel", timestamp: Date.now() }],
	{ messages: [], tools: [tool] }, config, controller.signal, streamFn,
);
const run = (async () => {
	for await (const _event of stream) {}
	return stream.result();
})();
await Promise.race([startedSignal, new Promise((_, reject) => setTimeout(() => reject(new Error("tools did not start")), 2000))]);
const requested = performance.now();
controller.abort();
await Promise.race([run, new Promise((_, reject) => setTimeout(() => reject(new Error("cancel did not settle")), 2000))]);
if (started.value !== calls || ended.value !== calls) throw new Error(`cleanup incomplete: started=${started.value} ended=${ended.value}`);
console.log(`AGENT_PARALLEL_CANCEL ${JSON.stringify({ calls, started: started.value, ended: ended.value, cancelled: true, cancel_to_settled_ms: performance.now() - requested })}`);
