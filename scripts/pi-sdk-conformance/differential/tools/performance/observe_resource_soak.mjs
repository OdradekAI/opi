import assert from "node:assert/strict";
import { AsyncLocalStorage, createHook } from "node:async_hooks";
import { getEventListeners } from "node:events";
import { readdirSync, readlinkSync } from "node:fs";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { setImmediate as turn, setTimeout as delay } from "node:timers/promises";
import { pathToFileURL } from "node:url";

const pkg = "@earendil-works/pi-ai";
const importer = pathToFileURL(join(process.argv[2], "node_modules", "package.json")).href;
const entry = import.meta.resolve(pkg, importer);
const { createModels, createProvider } = await import(entry);
const chat = await import(import.meta.resolve(`${pkg}/api/openai-completions`, importer));
const emit = (value) => process.stdout.write(`SOAK ${JSON.stringify(value)}\n`);
const scope = new AsyncLocalStorage();
const hooks = new Map();
createHook({
	init(id, type) {
		if (type !== "PROMISE" && scope.getStore()) hooks.set(id, type);
	},
	destroy(id) { hooks.delete(id); },
}).enable();

function descriptors() {
	const targets = readdirSync("/proc/self/fd").flatMap((fd) => {
		try { return [readlinkSync(`/proc/self/fd/${fd}`)]; }
		catch (error) { if (error.code !== "ENOENT") throw error; return []; }
	});
	return { fd: targets.length, sockets: targets.filter((path) => path.startsWith("socket:")).length };
}

async function checkpoint(witnesses, signals, deadlineSeconds) {
	const deadline = Date.now() + deadlineSeconds * 1000;
	for (let passes = 1; ; passes++) {
		await turn();
		globalThis.gc();
		await turn();
		const live = {};
		for (const [kind, ref] of witnesses) if (ref.deref()) live[kind] = (live[kind] ?? 0) + 1;
		const listeners = signals.reduce((sum, signal) => sum + getEventListeners(signal, "abort").length, 0);
		const pending = {};
		for (const type of hooks.values()) pending[type] = (pending[type] ?? 0) + 1;
		const fd = descriptors();
		if ((passes >= 4 && !Object.keys(live).length && !listeners && !Object.keys(pending).length && fd.sockets === 0)
			|| Date.now() >= deadline) {
			return { ...fd, live, listeners, pending, gc_passes: passes, rss: process.memoryUsage().rss,
				heap_used: process.memoryUsage().heapUsed };
		}
		if (passes >= 4) await delay(10);
	}
}

function witness(witnesses, kind, target) {
	witnesses.push([kind, new WeakRef(target)]);
}

const text = (key, index) => `${key}/${index};`;
const usage = ({ input, output, cacheRead, cacheWrite, totalTokens }) => [input, output, cacheRead, cacheWrite, totalTokens ?? 0];

async function readPrefix(iter, key) {
	assert.equal((await iter.next()).value.type, "start");
	const start = (await iter.next()).value;
	assert.equal(start.type, "text_start");
	assert.equal(start.contentIndex, 0);
	const first = (await iter.next()).value;
	assert.equal(first.type, "text_delta");
	assert.equal(first.contentIndex, 0);
	assert.equal(first.delta, text(key, 0));
	return first;
}

async function readText(iter, key, from, count) {
	for (let i = from; i < count; i++) {
		const event = (await iter.next()).value;
		assert.equal(event.type, "text_delta");
		assert.equal(event.contentIndex, 0);
		assert.equal(event.delta, text(key, i));
	}
	const expected = Array.from({ length: count }, (_, i) => text(key, i)).join("");
	const end = (await iter.next()).value;
	assert.equal(end.type, "text_end");
	assert.equal(end.contentIndex, 0);
	assert.equal(end.content, expected);
	return expected;
}

async function readTools(iter, fixture, witnesses) {
	assert.equal((await iter.next()).value.type, "start");
	const start = (await iter.next()).value;
	assert.equal(start.type, "toolcall_start");
	assert.equal(start.contentIndex, 0);
	assert.equal(start.partial.content[0].id, "call_1");
	assert.equal(start.partial.content[0].name, "write");
	const empty = (await iter.next()).value;
	assert.equal(empty.type, "toolcall_delta");
	assert.equal(empty.delta, "");
	const retained = [];
	const count = Math.ceil(fixture.args.length / fixture.slice_chars);
	for (let i = 0; i < count; i++) {
		const event = (await iter.next()).value;
		assert.equal(event.type, "toolcall_delta");
		assert.equal(event.contentIndex, 0);
		assert.equal(event.delta, fixture.args.slice(i * fixture.slice_chars, (i + 1) * fixture.slice_chars));
		if ([1, Math.floor(count / 2), count - 1].includes(i)) {
			retained.push(event);
			witness(witnesses, "tool_preview", event.partial.content[0].arguments);
			witness(witnesses, "tool_snapshot", event);
		}
	}
	const end = (await iter.next()).value;
	assert.equal(end.type, "toolcall_end");
	assert.equal(end.contentIndex, 0);
	const tool = { type: "toolCall", id: "call_1", name: "write", arguments: JSON.parse(fixture.args) };
	assert.deepEqual(end.toolCall, tool);
	assert.ok(retained.every((event) => event.partial && event.delta), "held snapshots were lost");
	return { tool, retained, count };
}

function makeConsumer(fixture) {
	const model = { id: "gpt-4o", name: "S04/S05 OpenAI Chat", provider: "openai", api: "openai-completions",
		baseUrl: fixture.origin, reasoning: false, input: ["text"], contextWindow: 128000, maxTokens: 4096,
		cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 } };
	const models = createModels();
	models.setProvider(createProvider({ id: "openai", models: [model], api: { stream: chat.stream, streamSimple: chat.streamSimple },
		auth: { apiKey: { name: "fixture", resolve: async () => ({ auth: { apiKey: fixture.synthetic_key } }) } } }));
	return async (command, key, witnesses, signals) => {
		const { mode, replay } = command;
		const controller = new AbortController();
		signals.push(controller.signal);
		const rawDone = Promise.withResolvers();
		const release = Promise.withResolvers();
		const proof = { status: 0, raw: 0, payload: 0 };
		witness(witnesses, "request_callbacks", proof);
		const stream = scope.run(true, () => models.streamSimple(model, { messages: [{
			role: "user", content: key, timestamp: 0,
		}] }, {
			apiKey: fixture.synthetic_key, signal: controller.signal, maxTokens: fixture.max_tokens,
			cacheRetention: "none", sessionId: key, maxRetries: 0, headers: { "x-opi-fixture-session": key },
			onPayload() { assert.equal(++proof.payload, 1); },
			onResponse(response) { assert.equal(proof.payload, 1); assert.equal(proof.status, 0); proof.status = response.status; },
			async onProviderStreamEvent(raw) {
				assert.equal(proof.status, 200);
				const index = proof.raw++;
				const choice = raw.choices[0];
				if (mode === "long") {
					assert.equal(raw.id, "chat_1");
					if (choice.finish_reason === "tool_calls") rawDone.resolve();
					return;
				}
				assert.equal(raw.id, key);
				if (mode === "stop" && index === 1) await release.promise;
				if (index < fixture.text_chunks) assert.equal(choice.delta.content, text(key, index));
				else { assert.equal(index, fixture.text_chunks); assert.equal(choice.finish_reason, "stop"); rawDone.resolve(); }
			},
		}));
		witness(witnesses, "stream", stream);
		let iter = mode === "unread" ? undefined : stream[Symbol.asyncIterator]();
		let tool, prefix;
		if (mode === "long") {
			tool = await readTools(iter, command, witnesses);
		} else if (mode !== "error" && mode !== "unread") {
			const event = await readPrefix(iter, key);
			witness(witnesses, "partial", event.partial);
			if (mode === "cancel") controller.abort();
			if (mode === "stop") {
				await iter.return();
				iter = undefined;
				release.resolve();
			}
		}
		if (mode === "stop" || mode === "unread") {
			await rawDone.promise;
			await turn(); // Allow producer cleanup without reading from its event queue.
			assert.equal(proof.raw, fixture.text_chunks + 1);
			if (!replay) return { status: proof.status, raw: proof.raw, delivery: "abandoned" };
			iter = stream[Symbol.asyncIterator]();
			if (mode === "unread") await readPrefix(iter, key);
		}
		if (!["error", "long"].includes(mode)) {
			prefix = await readText(iter, key, 1, mode === "cancel" ? 1 : fixture.text_chunks);
		}
		const value = await iter.next();
		assert.equal(value.done, false);
		const error = mode === "error" || mode === "cancel";
		const stop = { cancel: "aborted", error: "error", long: "toolUse" }[mode] ?? "stop";
		assert.equal(value.value.type, error ? "error" : "done");
		assert.equal(value.value.reason, stop);
		assert.equal((await iter.next()).done, true);
		const result = await stream.result();
		assert.equal(error ? value.value.error : value.value.message, result);
		assert.equal(result.stopReason, stop);
		assert.equal(result.model, model.id);
		assert.equal(result.provider, model.provider);
		assert.equal(result.api, model.api);
		witness(witnesses, "result", result);
		if (tool) {
			assert.deepEqual(result.content, [tool.tool]);
			witness(witnesses, "final_arguments", result.content[0].arguments);
			assert.equal(tool.retained.length, 3);
		} else if (prefix !== undefined) {
			assert.deepEqual(result.content.map((block) => [block.type, block.text]), [["text", prefix]]);
			assert.equal(result.responseId, key);
		} else assert.equal(result.content.length, 0);
		const accounting = error ? [0, 0, 0, 0, 0] : tool ? [1, 1, 0, 0, 2] : [11, 5, 0, 0, 16];
		assert.deepEqual(usage(result.usage), accounting);
		return { status: proof.status, raw: proof.raw, delivery: error ? "fulfilled-message" : "success",
			stop: tool ? "tool_use" : stop, usage: accounting, deltas: tool?.count ?? (mode === "error" ? 0 : mode === "cancel" ? 1 : fixture.text_chunks) };
	};
}

let consume, fixture;
emit({ entry });
for await (const line of createInterface({ input: process.stdin, crlfDelay: Infinity })) {
	const command = JSON.parse(line);
	if (command.op === "configure") {
		assert.match(command.origin, /^http:\/\/127\.0\.0\.1:\d+\/v1$/);
		fixture = command;
		consume = makeConsumer(fixture);
		emit({ ready: true });
	} else if (command.op === "sample") {
		const { count, concurrency, key_prefix: key } = command;
		const witnesses = [], signals = [];
		let next = 0;
		let active = 0;
		let peak = 0;
		let sample;
		await Promise.all(Array.from({ length: concurrency }, async () => {
			while (next < count) {
				const i = next++;
				peak = Math.max(peak, ++active);
				const result = await consume(command, `${key}/${i}`, witnesses, signals);
				active--;
				if (i === 0) sample = result;
				assert.equal(result.status, command.mode === "error" ? 418 : 200);
				const expectedRaw = { error: 0, cancel: 1, long: Math.ceil((command.args?.length ?? 0) / (command.slice_chars ?? 1)) + 2 }[command.mode];
				assert.equal(result.raw, expectedRaw ?? fixture.text_chunks + 1);
			}
		}));
		assert.equal(active, 0);
		const counts = {};
		for (const [kind] of witnesses) counts[kind] = (counts[kind] ?? 0) + 1;
		const resources = await checkpoint(witnesses, signals, fixture.cleanup_deadline_seconds);
		emit({ count, peak, sample, witnesses: counts, resources });
	} else if (command.op === "baseline") {
		emit(await checkpoint([], [], fixture.cleanup_deadline_seconds));
	} else {
		assert.equal(command.op, "finish");
		emit({ finished: true });
		break;
	}
}
